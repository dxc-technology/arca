# Disaster Recovery

Arca writes a `.meta` sidecar file alongside every blob, so that the object index can be rebuilt from the filesystem if the metadata database is lost. This page explains the recovery architecture, the tools, and what a rebuild from sidecars can and cannot restore.

!!! warning "What a rebuild cannot bring back"
    `arca recover` restores every object whose files are intact, but the sidecars do not hold everything the database did. See [What is restored and what is lost](#what-is-restored-and-what-is-lost), and prefer restoring a backup of the metadata database when you have one (see [Backup Strategy](#backup-strategy)).

## Filesystem as Source of Object Data

Every object stored in Arca produces two files:

1. **Blob file**: the object bytes (encrypted and/or compressed when those features are enabled), named by UUID
2. **`.meta` sidecar**: a JSON file describing the object (bucket, key, size, ETag, content type, metadata, encryption and compression parameters)

The deliberate write order ensures recoverability:

```
1. Write blob file  →  2. Write .meta sidecar  →  3. Insert into the metadata database
```

If the server crashes at any point:

- **After step 1 only**: orphaned blob, no sidecar — `arca fsck` detects and reports it
- **After step 2**: blob + sidecar exist but DB doesn't know — `arca recover` rebuilds the DB entry
- **After step 3**: fully consistent

## Sidecar `.meta` Format

Each sidecar file is a JSON document:

```json
{
  "bucket": "my-bucket",
  "key": "photos/2024/vacation.jpg",
  "size": 1234567,
  "etag": "d41d8cd98f00b204e9800998ecf8427e",
  "content_type": "image/jpeg",
  "last_modified": "2026-02-27T14:30:00Z",
  "metadata": {"x-amz-meta-author": "pietro"}
}
```

| Field | Description |
|-------|-------------|
| `bucket`, `key` | Object location |
| `size` | Plaintext size in bytes |
| `etag` | S3 ETag (the MD5 of the plaintext for single-part objects) |
| `content_type` | Content type, or `null` |
| `last_modified` | RFC 3339 timestamp |
| `metadata` | User and system metadata (`x-amz-meta-*`, `cache-control`, ...); empty when absent |
| `encryption` | *Optional.* Present on encrypted blobs: `algorithm` (`AES256` or `SSE-C`), `encrypted_dek`, `dek_nonce`, `nonce_prefix`, `key_id` |
| `compression` | *Optional.* Present on compressed blobs: `algorithm`, `chunk_size`, `original_size`, `compressed_size` |
| `version_id` | *Optional.* Version ID of an object written to a versioned bucket. Not set by v0.37.0 and earlier |
| `owner` | *Optional.* Owner of the object. Not set by v0.37.0 and earlier |
| `multipart_part` | *Optional.* `true` when the blob is a part of a multipart upload, not an object |
| `composite` | *Optional.* Present on a multipart object assembled without copying its parts: the list of parts (`blob_id`, `plaintext_size`, `plaintext_etag`, optional `encryption`). No blob file exists for a composite sidecar; reads stream from the parts. |

## Backup Strategy

To back up an Arca instance, you need:

| What | Path | Why |
|------|------|-----|
| Blob files + sidecars | `{data_dir}/blobs/` | Object data + metadata for recovery |
| Metadata database | `{data_dir}/arca.db` (SQLite), or your PostgreSQL database | Everything else: users, teams, grants, credentials, bucket configuration, tags, versions, retention, and the object index |
| Config file | `/etc/arca/config.toml` | Server settings |

!!! tip
    Back up the metadata database together with the blobs directory. `arca recover` can salvage the objects from the blobs directory alone, but the settings, tags, retention and legal hold cannot be rebuilt from sidecars (see [What is restored and what is lost](#what-is-restored-and-what-is-lost)).

## `arca recover`

Rebuild the database from sidecar files.

```bash
arca recover [--config-path <PATH>] [--dry-run] [--skip-verify]
```

Stop the server first: the command replaces its database.

### Step-by-Step Process

1. Reads every `.meta` sidecar under `{data_dir}/blobs/`, leaving out the ones that describe parts of multipart uploads.
2. Checks that the data of each object is on disk and matches its checksum (unless `--skip-verify`). A multipart object is checked part by part, a compressed one against its decompressed content.
3. Reads the existing SQLite database from a temporary copy in `data_dir`: the settings, the details of each object version and the delete markers. What cannot be read is reported and does not stop the rest.
4. Renames that database to `arca.db.bak-<timestamp>`, with its `-wal` and `-shm` files. It is never modified or deleted.
5. Creates a new database, loads the settings, and inserts the objects and the delete markers.

If the command is interrupted, or the settings could not be read and you want to try again, delete the new `arca.db`, rename the backup files back and run it again.

### PostgreSQL

With `metadata_backend = "postgres"` the rebuilt metadata goes to the database in `[storage.postgres]`. Recover refuses to run when it already contains buckets or objects: point the configuration at an empty database first. Only the sidecars are used, so everything in the last column of the table below is lost: if you have a `pg_dump` backup, restore it instead. An `arca.db` left in `data_dir` from before a migration to PostgreSQL is ignored, because it is out of date.

### What Is Restored and What Is Lost

The sidecars bring back the objects. The rest is in the database only, so it comes from the old SQLite database, as far as it can be read:

| Data | From the sidecars alone | With a readable old database |
|------|-------------------------|------------------------------|
| Objects, multipart ones included: content, size, ETag, content type, last-modified, metadata, encryption parameters | Yes | Yes |
| Versions, version IDs and object owner | Yes. Objects written by v0.37.0 and earlier have neither in their sidecar: the owner becomes `root`, and for the versions see [below](#duplicate-keys-and-versions) | Yes |
| Retention, legal hold, object tags, storage class, additional checksums (`x-amz-checksum-*`), part layout | No | Yes |
| Delete markers | No: an object hidden by a delete marker is visible again | Yes |
| Users, teams, grants, credentials, server settings | No | Yes |
| Bucket configuration and tags, empty buckets | Only the buckets that hold objects, with versioning enabled when a sidecar has a version ID | Yes |
| Unfinished multipart uploads | No: clients must start them again | No |
| Audit log, event log, replication journal, job history | No | No: they stay in the backup of the old database |

!!! warning "Object Lock"
    Without a readable old database, recovered versions have no retention and no legal hold: they can be deleted until you protect them again. The summary says how many versions got their details back (`With old details`), so compare it with the number of versions before you reopen the server to clients.

A deleted or overwritten object whose files had not been reclaimed yet also has a sidecar, so it can come back.

### Options

| Option | Description |
|--------|-------------|
| `--dry-run` | Print what would be recovered without modifying the database |
| `--skip-verify` | Skip MD5 checksum verification of blob files (faster) |
| `--config-path` | Path to the configuration file (default: `/etc/arca/config.toml`) |

### Usage

Always start with a dry run:

```bash
# Preview recovery
arca recover --dry-run

# Full recovery with checksum verification
arca recover

# Fast recovery (skip checksums — useful for very large datasets)
arca recover --skip-verify
```

### Duplicate Keys and Versions

Several sidecars can claim the same bucket and key. A sidecar that the old database knows gets its version ID from there. For the others, recover decides from the version ID in the sidecar and from the bucket's versioning state:

- **With a version ID**: each ID is a version, and the most recent one is current.
- **Without a version ID, bucket not versioned**: the most recent sidecar wins. The others are old copies not reclaimed yet, and are listed as `SUPERSEDED`.
- **Without a version ID, versioned bucket**: they are versions written by v0.37.0 or earlier, and each gets a new version ID. A single one becomes the `null` version.

If the old database is lost and no sidecar of the bucket has a version ID, recover cannot know that the bucket was versioned: only the most recent copy of each object is restored, and the older versions are among the superseded ones.

!!! danger "Check the list before running `arca gc`"
    The files of superseded and skipped objects are no longer referenced by the database, so [garbage collection](gc.md) deletes them. If you need them, copy them elsewhere before you run `arca gc`, or before you start a server that collects by itself (`[storage] blob_gc_enabled = true`, or any cluster node).

### Edge Cases

- **Multipart objects** with a missing or corrupted part are skipped with a warning that names the part.
- **Encrypted objects** are recovered without a checksum verification, because their content cannot be read without the key.
- **Orphaned sidecars** (no blob file), **malformed JSON** and **checksum mismatches** are skipped with a warning.

## `arca fsck`

Check consistency between the database and the filesystem, and with `--repair` fix what it finds.

```bash
arca fsck [--config-path <PATH>] [--verify-checksums] [--grace-seconds <SECONDS>]
          [--repair [--yes] [--delete] [--abort-uploads-older-than <DAYS>]]
```

The check types, the repair of each one, the options and the exit codes are in the [CLI reference](../guide/cli.md#arca-fsck). In short:

- `fsck` understands multipart objects: the parts of a completed upload and of an upload still in progress are live data, exactly as [`arca gc`](gc.md) sees them, so the two tools agree.
- On a running server, files younger than `--grace-seconds` (default one day) are skipped: they may belong to an upload in flight.
- Unfinished multipart uploads are listed with their age and size. They are the first thing to look at when a disk fills up for no visible reason ([Troubleshooting](troubleshooting.md)).
- `--repair` asks before each fix, can be interrupted with Ctrl+C and simply run again, quarantines orphaned files in `<data_dir>/lost+found/` unless `--delete`, and deletes the row of an object version only when its data is really gone.

### Usage

```bash
# Quick consistency check
arca fsck

# Full check including blob checksums (slow for large datasets)
arca fsck --verify-checksums

# Repair, asking before each fix
arca fsck --repair

# With the server stopped: repair everything, abort uploads older than 7 days
arca fsck --repair --yes --grace-seconds 0 --abort-uploads-older-than 7
```

### Data Integrity

`arca fsck` relies on two checks:

| What | How | Check |
|------|-----|-------|
| Blob content | MD5 of the blob file compared with the ETag stored in the database (the ETag of a single-part object is its MD5 hex digest, as the S3 protocol requires) | `CORRUPT` (only with `--verify-checksums`) |
| `.meta` sidecar | Field-by-field comparison of `bucket`, `key`, `size`, `etag` and (when the sidecar carries one) the version id with the database record; an unreadable or malformed sidecar is reported apart | `SIDECAR_MISMATCH`, `UNREADABLE_SIDECAR` |

!!! note
    These checks require the database to be intact. During `arca recover`, sidecars are trusted by necessity since there is nothing to compare against.

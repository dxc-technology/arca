//! Object tags converge between two nodes through the replication manifest
//! (TD-033). The same cases run on both metadata backends: SQLite with the unit
//! tests, PostgreSQL from `bin/test postgres`, which gives the databases.

use arca_core::store::{MetadataStore, WritePrecondition};
use arca_core::types::{BlobId, ObjectRecord};
use arca_storage::SqliteStore;
use chrono::{Duration, SubsecRound, Utc};

fn make_record(bucket: &str, key: &str) -> ObjectRecord {
    ObjectRecord {
        bucket: bucket.into(),
        key: key.into(),
        blob_id: BlobId::new(),
        size: 1,
        etag: "e".into(),
        content_type: None,
        // PostgreSQL keeps microseconds.
        last_modified: Utc::now().trunc_subsecs(6),
        metadata: Default::default(),
        encryption_algorithm: None,
        encryption_key_id: None,
        owner: "root".into(),
        version_id: None,
        is_latest: true,
        is_delete_marker: false,
        is_tombstone: false,
        retention_mode: None,
        retain_until_date: None,
        legal_hold_status: None,
        storage_class: "STANDARD".into(),
        checksum_algorithm: None,
        checksum_value: None,
        parts: None,
        replication_status: None,
        lock_updated_at: None,
        content_updated_at: None,
        tags: None,
    }
}

/// Every row of `from`, applied to `to` as anti-entropy does.
async fn sync(from: &dyn MetadataStore, to: &dyn MetadataStore) {
    for (_, row) in from.list_rows_changed_since(0, 1000).await.unwrap() {
        to.apply_remote_object(&row).await.unwrap();
    }
}

async fn missed_change_converges(a: &dyn MetadataStore, b: &dyn MetadataStore) {
    let tags = |v: &str| vec![("env".to_string(), v.to_string())];
    for s in [a, b] {
        s.create_bucket("b").await.unwrap();
    }
    a.put_object_tagged_if(&make_record("b", "k"), &WritePrecondition::default(), &tags("dev")).await.unwrap();
    sync(a, b).await;
    assert_eq!(b.get_object_tags("b", "k", "").await.unwrap(), tags("dev"), "tags come with the row");

    // b misses the change; the older copy it sends back does not undo it.
    let cursor = a.current_object_seq().await.unwrap();
    a.put_object_tags("b", "k", "", &tags("prod")).await.unwrap();
    assert_eq!(a.list_rows_changed_since(cursor, 10).await.unwrap().len(), 1, "fresh seq");
    sync(b, a).await;
    assert_eq!(a.get_object_tags("b", "k", "").await.unwrap(), tags("prod"));
    sync(a, b).await;
    assert_eq!(b.get_object_tags("b", "k", "").await.unwrap(), tags("prod"));

    // Two nodes that agree stop exchanging rows.
    let settled = (a.current_object_seq().await.unwrap(), b.current_object_seq().await.unwrap());
    sync(a, b).await;
    sync(b, a).await;
    assert_eq!((a.current_object_seq().await.unwrap(), b.current_object_seq().await.unwrap()), settled);

    // So does a removal, and an overwrite without tags clears them.
    assert!(a.delete_object_tags("b", "k", "").await.unwrap());
    assert!(!a.delete_object_tags("b", "k", "").await.unwrap());
    sync(a, b).await;
    assert!(b.get_object_tags("b", "k", "").await.unwrap().is_empty());
    a.put_object_tags("b", "k", "", &tags("x")).await.unwrap();
    sync(a, b).await;
    let mut newer = make_record("b", "k");
    newer.last_modified = Utc::now() + Duration::seconds(5);
    a.put_object(&newer).await.unwrap();
    sync(a, b).await;
    assert!(b.get_object_tags("b", "k", "").await.unwrap().is_empty());
}

async fn tags_and_locks_merge(a: &dyn MetadataStore, b: &dyn MetadataStore) {
    for s in [a, b] {
        s.create_bucket("b").await.unwrap();
        s.set_bucket_config("b", "versioning", "Enabled").await.unwrap();
    }
    let vid = a.put_object(&make_record("b", "k")).await.unwrap().1.unwrap();
    sync(a, b).await;
    let tags = vec![("a".to_string(), "1".to_string())];
    a.put_object_tags("b", "k", &vid, &tags).await.unwrap();
    b.set_object_legal_hold("b", "k", Some(&vid), Some("ON")).await.unwrap();
    sync(a, b).await;
    sync(b, a).await;
    for s in [a, b] {
        assert_eq!(s.get_object_tags("b", "k", &vid).await.unwrap(), tags);
        let row = s.get_object_version("b", "k", &vid).await.unwrap().unwrap();
        assert_eq!(row.legal_hold_status.as_deref(), Some("ON"));
    }
}

async fn newest_change_wins(s: &dyn MetadataStore) {
    s.create_bucket("b").await.unwrap();
    let tags = |v: &str| vec![("k".to_string(), v.to_string())];
    let now = Utc::now();
    s.apply_remote_object_tags("b", "k", "", &tags("early"), now).await.unwrap();
    assert!(s.get_object_tags("b", "k", "").await.unwrap().is_empty(), "no such version yet");

    s.put_object(&make_record("b", "k")).await.unwrap();
    let ahead = now + Duration::hours(1);
    s.apply_remote_object_tags("b", "k", "", &tags("new"), ahead).await.unwrap();
    s.apply_remote_object_tags("b", "k", "", &tags("old"), now).await.unwrap();
    assert_eq!(s.get_object_tags("b", "k", "").await.unwrap(), tags("new"));

    // The clock of the node that wrote "new" is an hour ahead.
    s.put_object_tags("b", "k", "", &tags("local")).await.unwrap();
    let set = s.get_object_tag_set("b", "k", "").await.unwrap().unwrap();
    assert_eq!(set.tags, tags("local"));
    assert!(set.updated_at.unwrap() > ahead);

    // A row from a node that does not send tags leaves them alone.
    let mut row = s.list_rows_changed_since(0, 10).await.unwrap().remove(0).1;
    row.tags = None;
    s.apply_remote_object(&row).await.unwrap();
    assert_eq!(s.get_object_tags("b", "k", "").await.unwrap(), tags("local"));
}

async fn sqlite() -> SqliteStore {
    SqliteStore::open_in_memory().await.unwrap()
}

#[tokio::test]
async fn a_missed_tag_change_converges_through_the_manifest() {
    missed_change_converges(&sqlite().await, &sqlite().await).await;
}

#[tokio::test]
async fn tag_and_lock_changes_merge_independently() {
    tags_and_locks_merge(&sqlite().await, &sqlite().await).await;
}

#[tokio::test]
async fn received_tags_apply_only_when_newer_and_a_local_change_always_wins() {
    newest_change_wins(&sqlite().await).await;
}

/// Needs two empty databases, `ARCA_TEST_PG_URL` followed by `_a` and `_b`.
#[cfg(feature = "postgres")]
#[tokio::test]
#[ignore = "needs PostgreSQL: run by bin/test postgres"]
async fn tags_converge_on_postgres() {
    let url = std::env::var("ARCA_TEST_PG_URL").expect("ARCA_TEST_PG_URL");
    let a = arca_storage::PgStore::open(&format!("{url}_a"), 4).await.unwrap();
    let b = arca_storage::PgStore::open(&format!("{url}_b"), 4).await.unwrap();
    for cluster_mode in [false, true] {
        for store in [&a, &b] {
            store.set_cluster_mode(cluster_mode);
        }
        missed_change_converges(&a, &b).await;
        reset(&a, &b).await;
        tags_and_locks_merge(&a, &b).await;
        reset(&a, &b).await;
        newest_change_wins(&a).await;
        reset(&a, &b).await;
    }
}

#[cfg(feature = "postgres")]
async fn reset(a: &arca_storage::PgStore, b: &arca_storage::PgStore) {
    for store in [a, b] {
        for (_, row) in store.list_rows_changed_since(0, 1000).await.unwrap() {
            let version = row.version_id.as_deref().unwrap_or("null");
            store.delete_object_version(&row.bucket, &row.key, version).await.unwrap();
        }
        store.purge_tombstones(Utc::now() + Duration::days(1)).await.unwrap();
        store.delete_bucket("b").await.unwrap();
    }
}

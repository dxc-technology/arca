-- Remove what deleted buckets left behind (same change as SQLite v30).
--
-- DeleteBucket used to keep the bucket's configuration and unfinished uploads,
-- so a bucket recreated with the same name inherited them, lifecycle expiration
-- rules included. The part blobs of these uploads become unreferenced: blob GC
-- (or `arca gc`) reclaims them.
DELETE FROM parts WHERE upload_id IN
    (SELECT upload_id FROM multipart_uploads WHERE bucket NOT IN (SELECT name FROM buckets));
DELETE FROM multipart_uploads WHERE bucket NOT IN (SELECT name FROM buckets);
DELETE FROM bucket_config WHERE bucket NOT IN (SELECT name FROM buckets);

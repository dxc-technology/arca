"""Integration tests for `arca recover`: the rebuilt database against the original.

Driven by `bin/test recover`, on both metadata backends:

  Phase SEED:   objects of every kind Arca stores (plain, overwritten,
                multipart, encrypted, compressed, SSE-C, versioned), and the
                snapshot of what S3 clients see, stored as an object itself.
  (bin/test stops Arca, loses the database on PostgreSQL, runs `arca recover`
   and starts Arca again.)
  Phase VERIFY: S3 clients see the same objects, versions and bytes.
"""

import datetime
import hashlib
import json
import os

import pytest
from botocore.exceptions import ClientError

from test_compression import _enable_compression

PHASE = os.environ.get("ARCA_RECOVER_PHASE")
# Users and bucket settings live only in the database: they survive when the
# old one is still readable, which is the SQLite scenario.
SETTINGS_KEPT = os.environ.get("ARCA_RECOVER_SETTINGS_KEPT") == "1"

pytestmark = pytest.mark.skipif(
    PHASE not in ("seed", "verify"),
    reason="recover tests run via `bin/test recover` (sets ARCA_RECOVER_PHASE)",
)

PLAIN = "recover-plain"
ENCRYPTED = "recover-encrypted"
COMPRESSED = "recover-compressed"
VERSIONED = "recover-versioned"
EMPTY = "recover-empty"
SNAPSHOT = "recover-snapshot"
# What only the database knows: locks, tags and a delete marker.
LOCKED = "recover-locked"
RETAIN_UNTIL = datetime.datetime(2099, 1, 1, tzinfo=datetime.timezone.utc)
DATA_BUCKETS = [PLAIN, ENCRYPTED, COMPRESSED, VERSIONED]

SSEC_KEY = bytes(range(32))
SSEC = {"SSECustomerAlgorithm": "AES256", "SSECustomerKey": SSEC_KEY}
MIB = 1024 * 1024


def _multipart(s3, bucket, key, fill):
    """Uploads a 5 MiB + 1 KiB object in two parts."""
    upload = s3.create_multipart_upload(Bucket=bucket, Key=key, Metadata={"kind": "multipart"})
    parts = []
    for number, body in enumerate((fill * (5 * MIB), fill * 1024), start=1):
        part = s3.upload_part(
            Bucket=bucket, Key=key, UploadId=upload["UploadId"], PartNumber=number, Body=body
        )
        parts.append({"PartNumber": number, "ETag": part["ETag"]})
    s3.complete_multipart_upload(
        Bucket=bucket, Key=key, UploadId=upload["UploadId"], MultipartUpload={"Parts": parts}
    )


def _snapshot(s3):
    """Every version S3 clients can list, with the MD5 of what they read."""
    out = {}
    for bucket in DATA_BUCKETS:
        rows = []
        for v in s3.list_object_versions(Bucket=bucket).get("Versions", []):
            extra = SSEC if v["Key"].startswith("ssec") else {}
            got = s3.get_object(Bucket=bucket, Key=v["Key"], VersionId=v["VersionId"], **extra)
            rows.append(
                {
                    "key": v["Key"],
                    "version": v["VersionId"],
                    "latest": v["IsLatest"],
                    "etag": v["ETag"],
                    "size": v["Size"],
                    "modified": v["LastModified"].isoformat(),
                    "owner": v["Owner"]["DisplayName"],
                    "md5": hashlib.md5(got["Body"].read()).hexdigest(),
                    "metadata": got["Metadata"],
                    "type": got["ContentType"],
                    "sse": got.get("ServerSideEncryption"),
                }
            )
        out[bucket] = rows
    return out


@pytest.mark.skipif(PHASE != "seed", reason="not the seed phase")
def test_seed(s3_client, endpoint_url):
    s3 = s3_client
    for bucket in [*DATA_BUCKETS, EMPTY, SNAPSHOT]:
        s3.create_bucket(Bucket=bucket)

    s3.put_object(
        Bucket=PLAIN, Key="dir/a.txt", Body=b"hello", ContentType="text/plain", Metadata={"x": "1"}
    )
    s3.put_object(Bucket=PLAIN, Key="overwritten", Body=b"old")
    s3.put_object(Bucket=PLAIN, Key="overwritten", Body=b"new")
    s3.put_object(Bucket=PLAIN, Key="empty", Body=b"")
    # A name that looks like the sidecar key of a multipart part.
    s3.put_object(
        Bucket=PLAIN, Key="odd#550e8400-e29b-41d4-a716-446655440000#1", Body=b"an object"
    )
    s3.put_object(Bucket=PLAIN, Key="ssec", Body=b"customer key", **SSEC)
    s3.copy_object(
        Bucket=PLAIN, Key="copy", CopySource={"Bucket": PLAIN, "Key": "dir/a.txt"}
    )
    _multipart(s3, PLAIN, "multipart", b"p")

    s3.put_bucket_encryption(
        Bucket=ENCRYPTED,
        ServerSideEncryptionConfiguration={
            "Rules": [{"ApplyServerSideEncryptionByDefault": {"SSEAlgorithm": "AES256"}}]
        },
    )
    s3.put_object(Bucket=ENCRYPTED, Key="small", Body=b"secret")
    _multipart(s3, ENCRYPTED, "multipart", b"e")

    _enable_compression(endpoint_url, COMPRESSED, "zstd")
    s3.put_object(Bucket=COMPRESSED, Key="text", Body=b"compress me " * 20_000)

    # `before` keeps its null version from before versioning was enabled.
    s3.put_object(Bucket=VERSIONED, Key="before", Body=b"null version")
    s3.put_bucket_versioning(
        Bucket=VERSIONED, VersioningConfiguration={"Status": "Enabled"}
    )
    for body in (b"one", b"two", b"three"):
        s3.put_object(Bucket=VERSIONED, Key="k", Body=body)
    _multipart(s3, VERSIONED, "k", b"v")
    s3.put_object(Bucket=VERSIONED, Key="before", Body=b"second")

    s3.put_bucket_tagging(Bucket=EMPTY, Tagging={"TagSet": [{"Key": "a", "Value": "b"}]})

    s3.create_bucket(Bucket=LOCKED, ObjectLockEnabledForBucket=True)
    for key in ("retained", "held", "hidden"):
        s3.put_object(Bucket=LOCKED, Key=key, Body=key.encode(), Tagging="k=" + key)
    s3.put_object_retention(
        Bucket=LOCKED,
        Key="retained",
        Retention={"Mode": "COMPLIANCE", "RetainUntilDate": RETAIN_UNTIL},
    )
    s3.put_object_legal_hold(Bucket=LOCKED, Key="held", LegalHold={"Status": "ON"})
    s3.delete_object(Bucket=LOCKED, Key="hidden")

    snapshot = _snapshot(s3)
    assert [len(snapshot[b]) for b in DATA_BUCKETS] == [7, 2, 1, 6]
    s3.put_object(Bucket=SNAPSHOT, Key="snapshot.json", Body=json.dumps(snapshot).encode())


@pytest.mark.skipif(PHASE != "verify", reason="not the verify phase")
class TestVerify:
    def test_same_objects_versions_and_bytes(self, s3_client):
        body = s3_client.get_object(Bucket=SNAPSHOT, Key="snapshot.json")["Body"].read()
        expected, got = json.loads(body), _snapshot(s3_client)
        for bucket in DATA_BUCKETS:
            assert got[bucket] == expected[bucket], bucket

    def test_versioning_is_enabled_again(self, s3_client):
        status = lambda b: s3_client.get_bucket_versioning(Bucket=b).get("Status")
        assert (status(VERSIONED), status(PLAIN)) == ("Enabled", None)

    @pytest.mark.skipif(not SETTINGS_KEPT, reason="the old database was lost")
    def test_settings_come_back_from_the_old_database(self, s3_client):
        tags = s3_client.get_bucket_tagging(Bucket=EMPTY)["TagSet"]
        assert tags == [{"Key": "a", "Value": "b"}]
        rules = s3_client.get_bucket_encryption(Bucket=ENCRYPTED)
        assert rules["ServerSideEncryptionConfiguration"]["Rules"]

    @pytest.mark.skipif(not SETTINGS_KEPT, reason="the old database was lost")
    def test_locks_tags_and_delete_markers_come_back(self, s3_client):
        s3 = s3_client
        kept = s3.get_object_retention(Bucket=LOCKED, Key="retained")["Retention"]
        assert (kept["Mode"], kept["RetainUntilDate"]) == ("COMPLIANCE", RETAIN_UNTIL)
        assert s3.get_object_legal_hold(Bucket=LOCKED, Key="held")["LegalHold"]["Status"] == "ON"
        for key in ("retained", "held"):
            tags = s3.get_object_tagging(Bucket=LOCKED, Key=key)["TagSet"]
            assert tags == [{"Key": "k", "Value": key}]
            version = s3.head_object(Bucket=LOCKED, Key=key)["VersionId"]
            with pytest.raises(ClientError) as refused:
                s3.delete_object(Bucket=LOCKED, Key=key, VersionId=version)
            assert refused.value.response["Error"]["Code"] == "AccessDenied"
        with pytest.raises(ClientError) as hidden:
            s3.get_object(Bucket=LOCKED, Key="hidden")
        assert hidden.value.response["Error"]["Code"] == "NoSuchKey"

    def test_the_rebuilt_database_accepts_writes(self, s3_client):
        s3_client.put_object(Bucket=VERSIONED, Key="k", Body=b"after")
        assert s3_client.get_object(Bucket=VERSIONED, Key="k")["Body"].read() == b"after"

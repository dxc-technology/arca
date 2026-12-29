"""Phase 29 — 3-node HA cluster integration tests.

Exercises a symmetric, fully-replicated 3-node cluster fronted by HAProxy:
- ARCA_ENDPOINT         — the load balancer (default: http://arca-lb:9000)
- ARCA_NODE1/2/3_ENDPOINT — each node directly (for per-node and catch-up checks)

`bin/test cluster` drives the topology: it brings the cluster up, then runs the
tests in PHASES, stopping/starting nodes BETWEEN phases (a node kill/restart
cannot be driven from inside a test container). Each test is tagged with the
topology it needs via a marker, and the runner selects them with `pytest -m`:

    cluster_full           all 3 up
    cluster_two_thirds     node 3 down (2/3 — quorum still met)
    cluster_one_third      nodes 2 & 3 down (1/3 — no quorum)
    cluster_restarted_alone  node 1 restarted while 2 & 3 are down: they are
                           listed as unreached seeds, the size stays 3
    cluster_catchup_verify all back up (anti-entropy must have converged)
    cluster_insufficient_storage  507 overlay (arca-3 on a tiny tmpfs)
    cluster_config_drift   drift overlay (arca-3 with a mismatched secret)
    cluster_config_drift_majority  drift overlays on BOTH arca-2 and arca-3
                           (distinct wrong secrets) — the aligned node must 503
    cluster_partition_before     all 3 up, seeds state for the partition phase
    cluster_partition_minority   arca-3 partitioned off (process ALIVE, network cut)
    cluster_partition_healed     partition healed (convergence + writability back)
    cluster_available_full       available-mode overlay, all 3 up
    cluster_available_split      available overlay, arca-3 partitioned (split brain)
    cluster_available_converged  available overlay, split healed (LWW winner only)
    cluster_available_minority   available overlay, only node 1 up (still writable)
    cluster_leader_full          all 3 up; verifies the worker-leader gate
    cluster_leader_failover      worker leader stopped; verifies role failover
    cluster_syncing_seed         all 3 up, seeds state for the readiness phase
    cluster_syncing_while_down   node 3 down; writes the data it must catch up on
    cluster_syncing_readiness    node 3 JUST restarted (no wait): 503 syncing must
                                 hold until the catch-up completes, then 200
    cluster_node_views_full      all 3 up; verifies the ?node= admin proxy
                                 (specific peer, self, all-merged, unknown node)
    cluster_node_views_degraded  node 3 down; ?node=<dead> answers 503 and the
                                 merged view shrinks to the eligible nodes
    cluster_blob_repair_seed     gc overlay, all 3 up; seeds the blob-repair
                                 guinea pig (the runner then deletes its payload
                                 file from node 3's volume and polls the volume
                                 until the proactive sweep restores it)
    cluster_blob_repair_verify   the restored blob must serve intact bytes
    cluster_gc_seed              gc overlay (tombstone_grace_seconds = 20),
                                 all 3 up; seeds the tombstone-GC guinea pig
    cluster_gc_blocked           node 3 down beyond the grace: the deletion's
                                 tombstone must block GC on the survivors
    cluster_gc_recovered         node 3 back: deletion learned (no resurrection
                                 anywhere), the GC guard releases

The partition markers rely on the compose dual-network design: `bin/cluster
partition <n>` cuts a node off the `cluster` network (inter-node traffic — the
seeds use cluster-only aliases) while this runner keeps reaching every node by
its plain service name over the never-partitioned `mgmt` network. After a heal
the node may re-attach with a NEW IP: HAProxy re-resolves it through Docker's
DNS, but only after its next resolution and health check, so post-heal
assertions always target the nodes directly, not the LB.

Cross-phase tests use DETERMINISTIC bucket/key names so a value written in one
phase can be asserted in a later one (the cluster volumes persist across the
node stop/start that happens between phases).
"""

import json
import os
import threading
import time
import uuid

import boto3
import pytest
import requests
from botocore.auth import S3SigV4Auth
from botocore.awsrequest import AWSRequest
from botocore.client import Config
from botocore.credentials import Credentials
from botocore.exceptions import ClientError


# Skip the module outside `bin/test cluster`: the node names exist only in its
# compose project, and against the developer's server the load-balancer tests
# would silently talk to a single node.
pytestmark = pytest.mark.skipif(
    not os.environ.get("ARCA_NODE1_ENDPOINT"),
    reason="cluster tests need the 3-node cluster of `bin/test cluster`",
)

LB = os.environ.get("ARCA_ENDPOINT", "http://arca-lb:9000")
NODES = {
    1: os.environ.get("ARCA_NODE1_ENDPOINT", "http://arca-1:9000"),
    2: os.environ.get("ARCA_NODE2_ENDPOINT", "http://arca-2:9000"),
    3: os.environ.get("ARCA_NODE3_ENDPOINT", "http://arca-3:9000"),
}
ACCESS_KEY = os.environ.get("AWS_ACCESS_KEY_ID", "AKIA5B6BSHJA8CIHZSVG")
SECRET_KEY = os.environ.get("AWS_SECRET_ACCESS_KEY", "hQBDe6WnX9umjbSGCrld7YRUoYfaQUhUcJS/UAgv")
REGION = "us-east-1"
# `[cluster] secret` of docker/cluster/config.toml.
CLUSTER_SECRET = "arca-itest-cluster-secret-3f9c2a71"

# Deterministic names for the values that must survive a node stop/start.
CATCHUP_BUCKET = "cluster-catchup"
CATCHUP_KEY = "catchup-object"
CATCHUP_BODY = b"written via the load balancer while node 3 was down"

FAILOVER_BUCKET = "cluster-failover"
FAILOVER_KEY = "failover-object"
FAILOVER_BODY = b"written while all nodes were up; must survive a node failure"

# Control-plane catch-up (phases B and D): a bucket and a credential created
# via the LB while node 3 is down, then verified directly on node 3 after its
# re-entry (the control-plane reconcile, not the object manifest, covers them).
CATCHUP_CP_BUCKET = "cluster-catchup-cp"
CATCHUP_CRED_DESC = "cluster-catchup-credential"

# Bucket deleted and recreated while node 3 is down (TD-059): seeded with a
# lifecycle rule, versioning and an upload in phase A, recreated with only
# versioning in phase B, checked on every node in phase D.
RECREATED_BUCKET = "cluster-recreated"

# Quorum-mode partition phase: deterministic names across its sub-phases.
PARTITION_BUCKET = "cluster-partition"
PARTITION_READ_KEY = "seeded-before-partition"
PARTITION_READ_BODY = b"seeded on all nodes before the partition"
PARTITION_MAJORITY_KEY = "written-on-majority-side"
PARTITION_MAJORITY_BODY = b"written on the majority side during the partition"

# Available-mode phase: split-brain writes to the same key, LWW at heal.
AVAIL_BUCKET = "cluster-available"
AVAIL_SEED_KEY = "seeded-everywhere"
AVAIL_SEED_BODY = b"seeded on all nodes before the split"
AVAIL_LWW_KEY = "split-brain-object"
AVAIL_LWW_LOSER = b"written FIRST, on the isolated side - must lose LWW"
AVAIL_LWW_WINNER = b"written LAST, on the majority side - must win LWW"

# Drift phase: seeded while ONE node is drifted (quorum still holds), then read
# back while TWO nodes are drifted (writes 503 but reads must keep working).
DRIFT_BUCKET = "cluster-drift"
DRIFT_KEY = "written-with-one-drifted-node"
DRIFT_BODY = b"written with one drifted node excluded from the quorum"

# Control-plane catch-up state (TD-016, in-progress multipart reconcile, lock
# changes stamp a fresh seq; the R5_* names are historical), seeded with all 3
# up (phase A), mutated while node 3 is down (phase B), verified on node 3
# after re-entry (phase D).
# Server-generated ids (user_id, grant_id, upload_id) are recovered in later
# phases by their deterministic username / grant name / object key.
R5_USERNAME = "cluster-r5-user"
R5_GRANT_NAME = "cluster-r5-grant"
R5_LOCK_BUCKET = "cluster-r5-lock"
R5_LOCK_KEY = "locked-object"
R5_LOCK_BODY = b"object-lock guinea pig"
R5_TAG_KEY = "cluster-r5-env"
R5_TAG_VALUE = "staging"
R5_MP_BUCKET = "cluster-r5-mp"
R5_MP_ABORT_KEY = "mp-aborted-while-node-down"
R5_MP_CATCHUP_KEY = "mp-created-while-node-down"
R5_MP_CATCHUP_BODY = b"single part uploaded while node 3 was down"

# Log level saved in phase A and reset in phase B: the runner reads the node
# logs to check that every node applied both (TD-062).
PEER_LOG_LEVEL = "info,arca_core=debug"


# ── Clients ──────────────────────────────────────────────────────────────────

def _s3(endpoint):
    """An S3 client with retries disabled so a 503/507 surfaces immediately."""
    return boto3.client(
        "s3",
        endpoint_url=endpoint,
        aws_access_key_id=ACCESS_KEY,
        aws_secret_access_key=SECRET_KEY,
        region_name=REGION,
        config=Config(retries={"max_attempts": 1, "mode": "standard"}),
    )


def _admin_get(endpoint, path):
    """Signed (SigV4) GET against an /admin/* endpoint, returning parsed JSON."""
    url = f"{endpoint}{path}"
    req = AWSRequest(method="GET", url=url, data="")
    S3SigV4Auth(Credentials(ACCESS_KEY, SECRET_KEY), "s3", REGION).add_auth(req)
    resp = requests.get(url, headers=dict(req.headers), timeout=10)
    resp.raise_for_status()
    return resp.json()


def _admin_post(endpoint, path, payload):
    """Signed (SigV4) POST against an /admin/* endpoint, returning parsed JSON."""
    url = f"{endpoint}{path}"
    data = json.dumps(payload)
    req = AWSRequest(
        method="POST", url=url, data=data, headers={"Content-Type": "application/json"}
    )
    S3SigV4Auth(Credentials(ACCESS_KEY, SECRET_KEY), "s3", REGION).add_auth(req)
    resp = requests.post(url, headers=dict(req.headers), data=data, timeout=10)
    resp.raise_for_status()
    return resp.json()


def _admin_request(method, endpoint, path, payload=None):
    """Signed (SigV4) request against an /admin/* endpoint."""
    url = f"{endpoint}{path}"
    data = json.dumps(payload) if payload is not None else ""
    headers = {"Content-Type": "application/json"} if payload is not None else {}
    req = AWSRequest(method=method, url=url, data=data, headers=headers)
    S3SigV4Auth(Credentials(ACCESS_KEY, SECRET_KEY), "s3", REGION).add_auth(req)
    resp = requests.request(method, url, headers=dict(req.headers), data=data, timeout=10)
    resp.raise_for_status()
    return resp.json() if resp.content else None


def _cluster_post(endpoint, path, payload):
    """Signed inter-node POST, as a peer sends it, returning parsed JSON."""
    url = f"{endpoint}{path}"
    data = json.dumps(payload)
    req = AWSRequest(
        method="POST",
        url=url,
        data=data,
        headers={"x-amz-arca-replication-source": "itest-peer"},
    )
    S3SigV4Auth(Credentials("arca-cluster", CLUSTER_SECRET), "s3", "arca").add_auth(req)
    resp = requests.post(url, headers=dict(req.headers), data=data, timeout=10)
    resp.raise_for_status()
    return resp.json()


def _object_row(endpoint, bucket, key):
    """The node's full metadata row of an object, read from its manifest."""
    since = 0
    while True:
        page = _cluster_post(endpoint, "/cluster/v1/manifest", {"since": since, "limit": 1000})
        for entry in page["entries"]:
            record = entry["record"]
            if record["bucket"] == bucket and record["key"] == key:
                return record
        assert page["entries"], f"{bucket}/{key} is not in the manifest of {endpoint}"
        since = page["cursor"]


def _r5_user_id(endpoint):
    """Resolves the catch-up user's server-generated id by its deterministic username."""
    users = _admin_get(endpoint, "/admin/users")
    for u in users:
        if u.get("username") == R5_USERNAME:
            return u["user_id"]
    return None


def _r5_grant_id(endpoint):
    """Resolves the catch-up grant's server-generated id by its deterministic name."""
    grants = _admin_get(endpoint, "/admin/grants")
    for g in grants:
        if g.get("name") == R5_GRANT_NAME:
            return g["grant_id"]
    return None


def _mp_upload_id(client, bucket, key):
    """Finds the in-progress multipart upload for `key`, if any."""
    uploads = client.list_multipart_uploads(Bucket=bucket).get("Uploads", [])
    for u in uploads:
        if u["Key"] == key:
            return u["UploadId"]
    return None


def _status_code(err: ClientError) -> int:
    return err.response["ResponseMetadata"]["HTTPStatusCode"]


def _ensure_bucket(client, bucket):
    """Create a bucket, tolerating the case where it already exists."""
    try:
        client.create_bucket(Bucket=bucket)
    except ClientError as e:
        if e.response["Error"]["Code"] not in ("BucketAlreadyOwnedByYou", "BucketAlreadyExists"):
            raise


def _wait_object(client, bucket, key, expected, timeout=30):
    """Poll until GET returns the expected bytes, or fail after `timeout`."""
    deadline = time.time() + timeout
    last = "never queried"
    while time.time() < deadline:
        try:
            body = client.get_object(Bucket=bucket, Key=key)["Body"].read()
            if body == expected:
                return
            last = f"body mismatch ({len(body)} vs {len(expected)} bytes)"
        except ClientError as e:
            last = e.response["Error"].get("Code", str(e))
        time.sleep(1)
    pytest.fail(f"{bucket}/{key} did not converge within {timeout}s: {last}")


def _wait_put(client, bucket, key, body, timeout=60):
    """Poll until a PUT succeeds (e.g. 503s while a healed node re-forms its
    quorum view), or fail after `timeout`."""
    deadline = time.time() + timeout
    last = "never attempted"
    while time.time() < deadline:
        try:
            client.put_object(Bucket=bucket, Key=key, Body=body)
            return
        except ClientError as e:
            last = e.response["Error"].get("Code", str(e))
        time.sleep(1)
    pytest.fail(f"PUT {bucket}/{key} kept failing for {timeout}s: {last}")


def _wait_bucket(client, bucket, timeout=90):
    """Poll until HeadBucket succeeds, or fail after `timeout`."""
    deadline = time.time() + timeout
    last = "never queried"
    while time.time() < deadline:
        try:
            client.head_bucket(Bucket=bucket)
            return
        except ClientError as e:
            last = e.response["Error"].get("Code", str(e))
        time.sleep(2)
    pytest.fail(f"bucket {bucket} did not appear within {timeout}s: {last}")


# ── Phase: all 3 nodes up ─────────────────────────────────────────────────────

def _wait_bucket_gone(client, bucket, timeout=30):
    """Poll until HeadBucket answers 404, or fail after `timeout`."""
    deadline = time.time() + timeout
    while time.time() < deadline:
        try:
            client.head_bucket(Bucket=bucket)
        except ClientError as e:
            if _status_code(e) == 404:
                return
        time.sleep(1)
    pytest.fail(f"bucket {bucket} still exists after {timeout}s")


@pytest.mark.cluster_full
def test_emptied_bucket_can_be_deleted():
    """Deleting the last object leaves a tombstone on every node (kept for the
    grace period); it must not keep the bucket from being deleted."""
    lb = _s3(LB)
    bucket = f"cl-empty-{uuid.uuid4().hex[:10]}"
    _ensure_bucket(lb, bucket)
    lb.put_object(Bucket=bucket, Key="k", Body=b"x")
    for n in (1, 2, 3):
        _wait_object(_s3(NODES[n]), bucket, "k", b"x", timeout=30)
    lb.delete_object(Bucket=bucket, Key="k")
    lb.delete_bucket(Bucket=bucket)
    for n in (1, 2, 3):
        _wait_bucket_gone(_s3(NODES[n]), bucket)


@pytest.mark.cluster_full
def test_emptied_versioned_bucket_can_be_deleted():
    """Same for a versioned bucket once every version and delete marker is
    deleted by version id; with a delete marker left it is still not empty."""
    lb = _s3(LB)
    bucket = f"cl-empty-v-{uuid.uuid4().hex[:10]}"
    _ensure_bucket(lb, bucket)
    lb.put_bucket_versioning(Bucket=bucket, VersioningConfiguration={"Status": "Enabled"})
    lb.put_object(Bucket=bucket, Key="k", Body=b"x")
    lb.delete_object(Bucket=bucket, Key="k")
    with pytest.raises(ClientError) as exc:
        lb.delete_bucket(Bucket=bucket)
    assert exc.value.response["Error"]["Code"] == "BucketNotEmpty"
    listing = lb.list_object_versions(Bucket=bucket)
    for entry in listing.get("Versions", []) + listing.get("DeleteMarkers", []):
        lb.delete_object(Bucket=bucket, Key=entry["Key"], VersionId=entry["VersionId"])
    lb.delete_bucket(Bucket=bucket)
    for n in (1, 2, 3):
        _wait_bucket_gone(_s3(NODES[n]), bucket)


@pytest.mark.cluster_full
def test_write_replicates_to_all_nodes():
    """A write through the LB becomes readable on every node (full replication)."""
    lb = _s3(LB)
    bucket = f"cl-repl-{uuid.uuid4().hex[:10]}"
    key = "obj"
    body = uuid.uuid4().bytes * 64  # 1 KiB of unique content
    _ensure_bucket(lb, bucket)
    lb.put_object(Bucket=bucket, Key=key, Body=body)
    for n in (1, 2, 3):
        _wait_object(_s3(NODES[n]), bucket, key, body, timeout=30)


@pytest.mark.cluster_full
def test_revoked_credential_is_refused_at_once_on_every_node():
    """A credential deactivated through node 1 is refused at once by nodes 2
    and 3, which had just used it and so had it cached: the replicated
    control-plane op must invalidate their identity cache, not leave the
    revocation to the cache's expiry (5 s; the check allows 2)."""
    created = _admin_post(NODES[1], "/admin/credentials", {"description": "cl-revoke"})
    ak, sk = created["access_key_id"], created["secret_access_key"]
    clients = {
        n: boto3.client(
            "s3",
            endpoint_url=NODES[n],
            aws_access_key_id=ak,
            aws_secret_access_key=sk,
            region_name=REGION,
            config=Config(retries={"max_attempts": 1, "mode": "standard"}),
        )
        for n in NODES
    }
    try:
        # The credential reaches every node; using it there caches it.
        deadline = time.time() + 30
        pending = set(NODES)
        while pending and time.time() < deadline:
            for n in list(pending):
                try:
                    clients[n].list_buckets()
                    pending.discard(n)
                except ClientError:
                    pass
            time.sleep(0.2)
        assert not pending, f"credential never usable on nodes {sorted(pending)}"
        for n in (2, 3):
            clients[n].list_buckets()

        _admin_request("PUT", NODES[1], f"/admin/credentials/{ak}", {"active": False})

        for n in (2, 3):
            deadline = time.time() + 2
            while True:
                try:
                    clients[n].list_buckets()
                except ClientError as e:
                    assert e.response["Error"]["Code"] == "InvalidAccessKeyId"
                    break
                assert time.time() < deadline, f"node {n} still accepts the revoked key"
                time.sleep(0.1)
    finally:
        _admin_request("DELETE", NODES[1], f"/admin/credentials/{ak}")


@pytest.mark.cluster_full
def test_read_after_write_via_lb():
    """An object is immediately readable through the LB after the write returns."""
    lb = _s3(LB)
    bucket = f"cl-raw-{uuid.uuid4().hex[:10]}"
    body = b"read-after-write payload"
    _ensure_bucket(lb, bucket)
    lb.put_object(Bucket=bucket, Key="k", Body=body)
    assert lb.get_object(Bucket=bucket, Key="k")["Body"].read() == body


@pytest.mark.cluster_full
def test_conditional_put_is_per_node_not_cluster_wide():
    """Pins the documented CAS boundary (TD-025: CAS is exact per node by design;
    owner-node forwarding is the tracked fix).

    Compare-and-swap is exact PER NODE, not cluster-wide: `put_object`
    commits locally, then fans out — there is no authoritative node per key.
    Two conditional PUTs against the same base ETag, landing on two DIFFERENT
    nodes, can both pass their local CAS and both commit (LWW picks a
    winner), instead of the cluster-wide "exactly one wins" a single node
    gives. This is a known, documented limitation (mitigated by a sticky load
    balancer so a given key's writers consistently land on the same node),
    not a bug — see TD-025.

    Whether both nodes accept is itself a race (each node's local commit
    fans out to its peers, and if that fan-out lands before the other node's
    own local check runs, that other node correctly emits 412 instead) — a
    small, fast body makes the peer catch up before the racing write even
    starts, so this uses large bodies to widen the window and retries across
    several fresh keys, requiring only ONE occurrence of "both nodes
    accepted" to demonstrate the boundary is real. If this stops reproducing
    at all across every attempt, the guarantee has silently changed and
    TD-025 / the HA docs need to be revisited.
    """
    lb = _s3(LB)
    bucket = f"cl-cas-boundary-{uuid.uuid4().hex[:10]}"
    _ensure_bucket(lb, bucket)

    payload_size = 4 * 1024 * 1024
    attempts = 15

    for attempt in range(attempts):
        key = f"k-{attempt}"
        lb.put_object(Bucket=bucket, Key=key, Body=b"base")
        _wait_object(lb, bucket, key, b"base", timeout=30)
        etag = lb.head_object(Bucket=bucket, Key=key)["ETag"]

        gate = threading.Barrier(2)
        codes = {}

        def write(node, body):
            cl = _s3(NODES[node])
            gate.wait()
            try:
                cl.put_object(Bucket=bucket, Key=key, Body=body, IfMatch=etag)
                codes[node] = 200
            except ClientError as e:
                codes[node] = e.response["ResponseMetadata"]["HTTPStatusCode"]

        threads = [
            threading.Thread(target=write, args=(1, bytes([65]) * payload_size)),
            threading.Thread(target=write, args=(2, bytes([66]) * payload_size)),
        ]
        for t in threads:
            t.start()
        for t in threads:
            t.join()

        if codes == {1: 200, 2: 200}:
            return

    pytest.fail(
        f"cluster-wide CAS boundary (TD-025) did not reproduce in {attempts} attempts — "
        "either the race window is too narrow here, or the guarantee has changed"
    )


@pytest.mark.cluster_full
def test_seed_failover_object():
    """Seed an object on all nodes; a later phase reads it after a node is killed."""
    lb = _s3(LB)
    _ensure_bucket(lb, FAILOVER_BUCKET)
    lb.put_object(Bucket=FAILOVER_BUCKET, Key=FAILOVER_KEY, Body=FAILOVER_BODY)
    for n in (1, 2, 3):
        _wait_object(_s3(NODES[n]), FAILOVER_BUCKET, FAILOVER_KEY, FAILOVER_BODY, timeout=30)


# ── Phase: node 3 down (2 of 3 — quorum still met) ────────────────────────────

@pytest.mark.cluster_two_thirds
def test_writable_with_quorum():
    """With 2 of 3 nodes up, a write still succeeds (majority quorum)."""
    lb = _s3(LB)
    bucket = f"cl-quorum-{uuid.uuid4().hex[:10]}"
    body = b"written with one node down"
    _ensure_bucket(lb, bucket)
    lb.put_object(Bucket=bucket, Key="k", Body=body)
    assert lb.get_object(Bucket=bucket, Key="k")["Body"].read() == body


@pytest.mark.cluster_full
def test_log_level_saved_on_one_node():
    _admin_request(
        "PUT", NODES[1], "/admin/settings/log_level", {"value": PEER_LOG_LEVEL}
    )
    for endpoint in NODES.values():
        level = _admin_get(endpoint, "/admin/settings")["log_level"]
        assert level["value"] == PEER_LOG_LEVEL


@pytest.mark.cluster_full
def test_lifecycle_interval_locked_by_config_file():
    """The cluster configs set [lifecycle] interval_seconds = 5."""
    settings = _admin_get(NODES[1], "/admin/settings")
    assert settings["lifecycle_evaluation_interval"] == {
        "value": "5", "source": "config_file", "readonly": True,
    }
    with pytest.raises(requests.HTTPError) as refused:
        _admin_request(
            "PUT",
            NODES[1],
            "/admin/settings/lifecycle_evaluation_interval",
            {"value": "120"},
        )
    assert refused.value.response.status_code == 409


@pytest.mark.cluster_full
def test_r5_seed_control_state_everywhere():
    """Seed the control-plane catch-up state with all 3 nodes up.

    A user with an attached grant, an Object-Lock bucket with one object, and
    an in-progress multipart upload — each verified to have replicated to node
    3 BEFORE it goes down, so the phase-B mutations (detach, retention change,
    abort) are real changes node 3 must learn at re-entry via the snapshot
    reconcile, not state it never had.
    """
    # User + grant + attachment via the LB.
    user = _admin_request("POST", LB, "/admin/users", {"username": R5_USERNAME})
    grant = _admin_request(
        "POST",
        LB,
        "/admin/grants",
        {
            "name": R5_GRANT_NAME,
            "description": "r5 catch-up grant",
            "document": {
                "Version": "2012-10-17",
                "Statement": [
                    {
                        "Effect": "Allow",
                        "Action": ["s3:GetObject"],
                        "Resource": ["arn:aws:s3:::cluster-r5-*/*"],
                    }
                ],
            },
        },
    )
    _admin_request(
        "PUT", LB, f"/admin/users/{user['user_id']}/grants/{grant['grant_id']}"
    )

    # Object-Lock bucket (versioned by construction) with one object.
    lb = _s3(LB)
    try:
        lb.create_bucket(Bucket=R5_LOCK_BUCKET, ObjectLockEnabledForBucket=True)
    except ClientError as e:
        if e.response["Error"]["Code"] not in ("BucketAlreadyOwnedByYou", "BucketAlreadyExists"):
            raise
    lb.put_object(Bucket=R5_LOCK_BUCKET, Key=R5_LOCK_KEY, Body=R5_LOCK_BODY)

    # An in-progress multipart upload with one part, to be aborted in phase B.
    _ensure_bucket(lb, R5_MP_BUCKET)
    mp = lb.create_multipart_upload(Bucket=R5_MP_BUCKET, Key=R5_MP_ABORT_KEY)
    lb.upload_part(
        Bucket=R5_MP_BUCKET,
        Key=R5_MP_ABORT_KEY,
        UploadId=mp["UploadId"],
        PartNumber=1,
        Body=b"part to be discarded by the abort",
    )

    # Everything must be visible on node 3 before the phase ends.
    node3 = _s3(NODES[3])
    deadline = time.time() + 60
    while time.time() < deadline:
        uid = _r5_user_id(NODES[3])
        attached = bool(uid) and any(
            g.get("name") == R5_GRANT_NAME
            for g in _admin_get(NODES[3], f"/admin/users/{uid}/grants")
        )
        mp_seen = _mp_upload_id(node3, R5_MP_BUCKET, R5_MP_ABORT_KEY) is not None
        if attached and mp_seen:
            break
        time.sleep(2)
    else:
        pytest.fail("catch-up seed state did not replicate to node 3 within 60s")
    _wait_object(node3, R5_LOCK_BUCKET, R5_LOCK_KEY, R5_LOCK_BODY, timeout=30)


def _lifecycle_rules(client, bucket):
    """The bucket's lifecycle rules, or [] when it has no configuration."""
    try:
        return client.get_bucket_lifecycle_configuration(Bucket=bucket)["Rules"]
    except ClientError as e:
        if e.response["Error"]["Code"] != "NoSuchLifecycleConfiguration":
            raise
        return []


@pytest.mark.cluster_full
def test_delete_bucket_refused_while_a_peer_holds_an_object():
    """DeleteBucket on node 1 is refused when only node 2 holds an object of
    the bucket, i.e. node 1 missed the fan-out (decision H14)."""
    node1 = _s3(NODES[1])
    bucket = f"cl-peer-object-{uuid.uuid4().hex[:10]}"
    node1.create_bucket(Bucket=bucket)
    node1.put_object(Bucket=bucket, Key="k", Body=b"x")
    row = _object_row(NODES[1], bucket, "k")
    node1.delete_object(Bucket=bucket, Key="k")
    # Another key, so that the tombstone of "k" does not win over it.
    _cluster_post(NODES[2], "/cluster/v1/object", {**row, "key": "only-on-node-2"})
    with pytest.raises(ClientError) as exc:
        node1.delete_bucket(Bucket=bucket)
    assert exc.value.response["Error"]["Code"] == "BucketNotEmpty"
    node1.head_bucket(Bucket=bucket)


@pytest.mark.cluster_full
def test_recreated_bucket_seed():
    """Give a bucket a configuration and an unfinished upload on every node."""
    lb = _s3(LB)
    _ensure_bucket(lb, RECREATED_BUCKET)
    lb.put_bucket_lifecycle_configuration(
        Bucket=RECREATED_BUCKET,
        LifecycleConfiguration={
            "Rules": [
                {
                    "ID": "expire",
                    "Status": "Enabled",
                    "Filter": {"Prefix": ""},
                    "Expiration": {"Days": 1},
                }
            ]
        },
    )
    lb.create_multipart_upload(Bucket=RECREATED_BUCKET, Key="unfinished")
    node3 = _s3(NODES[3])
    deadline = time.time() + 60
    while time.time() < deadline:
        try:
            if _lifecycle_rules(node3, RECREATED_BUCKET) and _mp_upload_id(
                node3, RECREATED_BUCKET, "unfinished"
            ):
                return
        except ClientError:
            pass  # the bucket itself has not reached node 3 yet
        time.sleep(1)
    pytest.fail("the bucket's configuration did not reach node 3 within 60s")


@pytest.mark.cluster_two_thirds
def test_recreate_bucket_while_node_down():
    """Delete and recreate the bucket while node 3 still holds the old one."""
    lb = _s3(LB)
    lb.delete_bucket(Bucket=RECREATED_BUCKET)
    lb.create_bucket(Bucket=RECREATED_BUCKET)
    lb.put_bucket_versioning(
        Bucket=RECREATED_BUCKET, VersioningConfiguration={"Status": "Enabled"}
    )
    assert _lifecycle_rules(lb, RECREATED_BUCKET) == []


@pytest.mark.cluster_two_thirds
def test_failover_read_after_node_down():
    """An object seeded while all nodes were up is still readable after a failure."""
    lb = _s3(LB)
    assert lb.get_object(Bucket=FAILOVER_BUCKET, Key=FAILOVER_KEY)["Body"].read() == FAILOVER_BODY


@pytest.mark.cluster_two_thirds
def test_catchup_write_while_node_down():
    """Write the catch-up object while node 3 is down; it lands on nodes 1 & 2."""
    lb = _s3(LB)
    _ensure_bucket(lb, CATCHUP_BUCKET)
    lb.put_object(Bucket=CATCHUP_BUCKET, Key=CATCHUP_KEY, Body=CATCHUP_BODY)
    # Node 3 is down here, so it cannot have it yet — verified in a later phase.
    for n in (1, 2):
        _wait_object(_s3(NODES[n]), CATCHUP_BUCKET, CATCHUP_KEY, CATCHUP_BODY, timeout=30)


@pytest.mark.cluster_two_thirds
def test_reset_log_level_while_node_down():
    """Node 3 must learn the reset from the control-plane reconcile."""
    _admin_request("DELETE", NODES[1], "/admin/settings/log_level")


@pytest.mark.cluster_two_thirds
def test_control_plane_write_while_node_down():
    """Seed CONTROL-PLANE state (a bucket and a credential) while node 3 is down.

    Objects travel via the anti-entropy manifest; buckets and credentials via
    the control-plane reconcile. Both must reach node 3 after its re-entry —
    verified in the catch-up phase.
    """
    lb = _s3(LB)
    _ensure_bucket(lb, CATCHUP_CP_BUCKET)
    created = _admin_post(LB, "/admin/credentials", {"description": CATCHUP_CRED_DESC})
    assert created["access_key_id"]


@pytest.mark.cluster_two_thirds
def test_r5_detach_grant_while_node_down():
    """Revoke the catch-up grant attachment while node 3 is down (TD-016).

    Node 3 holds the attachment: only the user_grant tombstone in the snapshot
    reconcile can revoke it at re-entry — real-time fan-out cannot reach a dead
    node, and before v0.26.0 this family was not reconciled at all.
    """
    uid = _r5_user_id(LB)
    gid = _r5_grant_id(LB)
    assert uid and gid, "catch-up user/grant must exist from phase A"
    _admin_request("DELETE", LB, f"/admin/users/{uid}/grants/{gid}")


@pytest.mark.cluster_two_thirds
def test_r5_bucket_config_and_tags_while_node_down():
    """Change bucket_config (versioning) and the bucket tag set while node 3 is
    down (TD-016): both families must reach it via the snapshot reconcile."""
    lb = _s3(LB)
    lb.put_bucket_versioning(
        Bucket=CATCHUP_CP_BUCKET, VersioningConfiguration={"Status": "Enabled"}
    )
    lb.put_bucket_tagging(
        Bucket=FAILOVER_BUCKET,
        Tagging={"TagSet": [{"Key": R5_TAG_KEY, "Value": R5_TAG_VALUE}]},
    )


@pytest.mark.cluster_two_thirds
def test_r5_retention_change_while_node_down():
    """Set Object-Lock retention while node 3 is down: the lock UPDATE now
    stamps a fresh seq, so the changed-since manifest carries it at re-entry."""
    import datetime

    lb = _s3(LB)
    lb.put_object_retention(
        Bucket=R5_LOCK_BUCKET,
        Key=R5_LOCK_KEY,
        Retention={
            "Mode": "GOVERNANCE",
            "RetainUntilDate": datetime.datetime(2030, 1, 1, tzinfo=datetime.timezone.utc),
        },
    )


@pytest.mark.cluster_two_thirds
def test_object_tags_change_while_node_down():
    """Change the tags of an object while node 3 is down (TD-033)."""
    _s3(LB).put_object_tagging(
        Bucket=R5_LOCK_BUCKET,
        Key=R5_LOCK_KEY,
        Tagging={"TagSet": [{"Key": "changed", "Value": "while-down"}]},
    )


@pytest.mark.cluster_two_thirds
def test_r5_abort_multipart_while_node_down():
    """Abort the phase-A multipart upload while node 3 is down: node 3
    still holds the upload row — only the multipart tombstone can close it at
    re-entry (and stop it from resurrecting on nodes 1/2)."""
    lb = _s3(LB)
    upload_id = _mp_upload_id(lb, R5_MP_BUCKET, R5_MP_ABORT_KEY)
    assert upload_id, "phase-A multipart upload must still be in progress"
    lb.abort_multipart_upload(
        Bucket=R5_MP_BUCKET, Key=R5_MP_ABORT_KEY, UploadId=upload_id
    )


@pytest.mark.cluster_two_thirds
def test_r5_create_multipart_while_node_down():
    """Begin a NEW multipart upload while node 3 is down: at re-entry node
    3 must learn the upload AND its part row from the snapshot, then be able to
    Complete it by fetching the part bytes from a peer."""
    lb = _s3(LB)
    mp = lb.create_multipart_upload(Bucket=R5_MP_BUCKET, Key=R5_MP_CATCHUP_KEY)
    lb.upload_part(
        Bucket=R5_MP_BUCKET,
        Key=R5_MP_CATCHUP_KEY,
        UploadId=mp["UploadId"],
        PartNumber=1,
        Body=R5_MP_CATCHUP_BODY,
    )


# ── Phase: nodes 2 & 3 down (1 of 3 — no quorum) ──────────────────────────────

@pytest.mark.cluster_one_third
def test_write_rejected_without_quorum():
    """In quorum mode with only 1 of 3 up, a write is refused with 503."""
    # Hit node 1 directly: the LB is fine but this is deterministic, and the
    # quorum gate lives on the node, not the balancer.
    node1 = _s3(NODES[1])
    with pytest.raises(ClientError) as exc:
        node1.put_object(Bucket=FAILOVER_BUCKET, Key="no-quorum", Body=b"x")
    assert _status_code(exc.value) == 503
    assert exc.value.response["Error"]["Code"] == "ServiceUnavailable"


@pytest.mark.cluster_one_third
def test_delete_objects_rejected_without_quorum():
    """DeleteObjects is refused as a whole with 503, like DeleteObject: never
    a 200 carrying one error per key, which clients that only check the status
    (and the console) took for a success."""
    node1 = _s3(NODES[1])
    with pytest.raises(ClientError) as exc:
        node1.delete_objects(
            Bucket=FAILOVER_BUCKET,
            Delete={"Objects": [{"Key": FAILOVER_KEY}], "Quiet": True},
        )
    assert _status_code(exc.value) == 503
    assert exc.value.response["Error"]["Code"] == "ServiceUnavailable"
    assert node1.get_object(Bucket=FAILOVER_BUCKET, Key=FAILOVER_KEY)["Body"].read() == FAILOVER_BODY


@pytest.mark.cluster_one_third
def test_notification_removal_rejected_without_quorum():
    """An empty notification configuration (the S3 way to remove it) is a
    write: refused with 503, not a 200 that removed nothing."""
    node1 = _s3(NODES[1])
    with pytest.raises(ClientError) as exc:
        node1.put_bucket_notification_configuration(
            Bucket=FAILOVER_BUCKET, NotificationConfiguration={}
        )
    assert _status_code(exc.value) == 503


@pytest.mark.cluster_one_third
def test_admin_write_rejected_without_quorum():
    """An admin write refused by the write gate is a 503 ServiceUnavailable
    with the gate's message, not a 500 InternalError."""
    with pytest.raises(requests.HTTPError) as exc:
        _admin_request(
            "POST", NODES[1], "/admin/users",
            {"username": f"no-quorum-{uuid.uuid4().hex[:8]}", "description": ""},
        )
    resp = exc.value.response
    assert resp.status_code == 503
    assert resp.json()["error"] == "ServiceUnavailable"
    assert "write quorum" in resp.json()["message"]
    assert resp.headers.get("Retry-After") == "5"


@pytest.mark.cluster_one_third
def test_read_still_works_without_quorum():
    """Reads are never gated by quorum — a previously written object still reads."""
    node1 = _s3(NODES[1])
    assert node1.get_object(Bucket=FAILOVER_BUCKET, Key=FAILOVER_KEY)["Body"].read() == FAILOVER_BODY


# ── Phase: all nodes back up (anti-entropy must have converged) ────────────────

@pytest.mark.cluster_catchup_verify
def test_catchup_converges_on_returned_node():
    """The object written while node 3 was down appears on it via anti-entropy."""
    # Generous timeout: anti-entropy runs on a timer (a few seconds in the test
    # config), plus the node needs to rejoin and re-establish peers first.
    _wait_object(_s3(NODES[3]), CATCHUP_BUCKET, CATCHUP_KEY, CATCHUP_BODY, timeout=90)


@pytest.mark.cluster_catchup_verify
def test_bucket_catchup_on_returned_node():
    """The bucket created while node 3 was down appears on it via the
    control-plane reconcile."""
    _wait_bucket(_s3(NODES[3]), CATCHUP_CP_BUCKET, timeout=90)


@pytest.mark.cluster_catchup_verify
def test_credential_catchup_on_returned_node():
    """The credential created while node 3 was down appears on it via the
    control-plane reconcile."""
    deadline = time.time() + 90
    last = None
    while time.time() < deadline:
        last = _admin_get(NODES[3], "/admin/credentials")
        if any(c.get("description") == CATCHUP_CRED_DESC for c in last):
            return
        time.sleep(2)
    pytest.fail(
        f"credential '{CATCHUP_CRED_DESC}' did not appear on node 3 within 90s: {last}"
    )


@pytest.mark.cluster_catchup_verify
def test_recreated_bucket_inherits_nothing_from_returned_node():
    """Node 3 drops the old bucket's lifecycle rule and upload, learns the new
    bucket's setting, and pushes nothing back to the other nodes (TD-059)."""
    node3 = _s3(NODES[3])
    deadline = time.time() + 90
    while time.time() < deadline:
        versioning = node3.get_bucket_versioning(Bucket=RECREATED_BUCKET).get("Status")
        rules = _lifecycle_rules(node3, RECREATED_BUCKET)
        upload = _mp_upload_id(node3, RECREATED_BUCKET, "unfinished")
        if versioning == "Enabled" and not rules and upload is None:
            break
        time.sleep(1)
    else:
        pytest.fail(
            f"node 3 did not converge: versioning={versioning}, rules={rules}, upload={upload}"
        )
    # Nodes 1 and 2 have pulled node 3's snapshot by now (it runs every few
    # seconds); give them two more rounds before checking.
    time.sleep(10)
    for n in NODES:
        client = _s3(NODES[n])
        assert _lifecycle_rules(client, RECREATED_BUCKET) == [], f"node {n}"
        assert _mp_upload_id(client, RECREATED_BUCKET, "unfinished") is None, f"node {n}"
        assert client.get_bucket_versioning(Bucket=RECREATED_BUCKET)["Status"] == "Enabled"


@pytest.mark.cluster_catchup_verify
def test_r5_detach_reconciled_on_returned_node():
    """The grant attachment revoked while node 3 was down is gone on it (TD-016):
    the user_grant tombstone won over node 3's stale alive row."""
    deadline = time.time() + 90
    last = "user not found"
    while time.time() < deadline:
        uid = _r5_user_id(NODES[3])
        if uid:
            grants = _admin_get(NODES[3], f"/admin/users/{uid}/grants")
            if not any(g.get("name") == R5_GRANT_NAME for g in grants):
                return
            last = f"attachment still present: {[g.get('name') for g in grants]}"
        time.sleep(2)
    pytest.fail(f"grant detach did not reconcile to node 3 within 90s: {last}")


@pytest.mark.cluster_catchup_verify
def test_r5_bucket_config_and_tags_reconciled_on_returned_node():
    """The versioning flip and the bucket tag set changed while node 3 was down
    arrive via the snapshot reconcile (TD-016)."""
    node3 = _s3(NODES[3])
    deadline = time.time() + 90
    last = "never queried"
    while time.time() < deadline:
        try:
            versioning = node3.get_bucket_versioning(Bucket=CATCHUP_CP_BUCKET).get("Status")
            tags = {
                t["Key"]: t["Value"]
                for t in node3.get_bucket_tagging(Bucket=FAILOVER_BUCKET)["TagSet"]
            }
            if versioning == "Enabled" and tags.get(R5_TAG_KEY) == R5_TAG_VALUE:
                return
            last = f"versioning={versioning}, tags={tags}"
        except ClientError as e:
            last = e.response["Error"].get("Code", str(e))
        time.sleep(2)
    pytest.fail(f"bucket config/tags did not reconcile to node 3 within 90s: {last}")


@pytest.mark.cluster_catchup_verify
def test_r5_retention_reconciled_on_returned_node():
    """The retention set while node 3 was down appears on it: the lock
    UPDATE stamped a fresh seq, so the changed-since manifest re-delivered the
    row with the lock columns."""
    node3 = _s3(NODES[3])
    deadline = time.time() + 90
    last = "never queried"
    while time.time() < deadline:
        try:
            retention = node3.get_object_retention(
                Bucket=R5_LOCK_BUCKET, Key=R5_LOCK_KEY
            )["Retention"]
            if retention.get("Mode") == "GOVERNANCE":
                return
            last = f"retention={retention}"
        except ClientError as e:
            last = e.response["Error"].get("Code", str(e))
        time.sleep(2)
    pytest.fail(f"retention change did not reconcile to node 3 within 90s: {last}")


@pytest.mark.cluster_catchup_verify
def test_object_tags_reconciled_on_returned_node():
    """The tag change node 3 missed reaches it with the changed-since manifest."""
    expected = [{"Key": "changed", "Value": "while-down"}]
    deadline = time.time() + 90
    last = "never queried"
    while time.time() < deadline:
        try:
            last = _s3(NODES[3]).get_object_tagging(Bucket=R5_LOCK_BUCKET, Key=R5_LOCK_KEY)["TagSet"]
            if last == expected:
                return
        except ClientError as e:
            last = e.response["Error"].get("Code", str(e))
        time.sleep(2)
    pytest.fail(f"tag change did not reconcile to node 3 within 90s: {last}")


@pytest.mark.cluster_catchup_verify
def test_r5_aborted_multipart_gone_everywhere():
    """The upload aborted while node 3 was down is closed on it at re-entry and
    does NOT resurrect on nodes 1/2 from node 3's stale row (multipart tombstone)."""
    deadline = time.time() + 90
    while time.time() < deadline:
        if _mp_upload_id(_s3(NODES[3]), R5_MP_BUCKET, R5_MP_ABORT_KEY) is None:
            break
        time.sleep(2)
    else:
        pytest.fail("aborted multipart upload still listed on node 3 after 90s")
    for n in (1, 2):
        assert _mp_upload_id(_s3(NODES[n]), R5_MP_BUCKET, R5_MP_ABORT_KEY) is None, (
            f"aborted upload resurrected on node {n}"
        )


@pytest.mark.cluster_catchup_verify
def test_r5_multipart_completes_on_returned_node():
    """The upload begun while node 3 was down can be COMPLETED on node 3:
    the upload + part rows arrive via the snapshot reconcile, and the part
    bytes — never fanned out to a dead node — are fetched from a peer by the
    concat pre-check (or already repaired by anti-entropy)."""
    node3 = _s3(NODES[3])
    deadline = time.time() + 90
    upload_id, parts = None, []
    while time.time() < deadline:
        upload_id = _mp_upload_id(node3, R5_MP_BUCKET, R5_MP_CATCHUP_KEY)
        if upload_id:
            parts = node3.list_parts(
                Bucket=R5_MP_BUCKET, Key=R5_MP_CATCHUP_KEY, UploadId=upload_id
            ).get("Parts", [])
            if parts:
                break
        time.sleep(2)
    else:
        pytest.fail(
            f"multipart catch-up incomplete on node 3 after 90s: "
            f"upload_id={upload_id}, parts={parts}"
        )
    node3.complete_multipart_upload(
        Bucket=R5_MP_BUCKET,
        Key=R5_MP_CATCHUP_KEY,
        UploadId=upload_id,
        MultipartUpload={
            "Parts": [{"PartNumber": p["PartNumber"], "ETag": p["ETag"]} for p in parts]
        },
    )
    _wait_object(node3, R5_MP_BUCKET, R5_MP_CATCHUP_KEY, R5_MP_CATCHUP_BODY, timeout=30)

    # The part layout is part of the replicated object row (TD-046): the other
    # nodes can serve part 1 of it and know it has one part.
    for node in (1, 2):
        client = _s3(NODES[node])
        deadline = time.time() + 60
        while True:
            try:
                got = client.get_object(Bucket=R5_MP_BUCKET, Key=R5_MP_CATCHUP_KEY, PartNumber=1)
                if got["PartsCount"] == 1 and got["Body"].read() == R5_MP_CATCHUP_BODY:
                    break
            except (ClientError, KeyError):
                pass
            if time.time() > deadline:
                pytest.fail(f"node {node} did not learn the part layout of the completed upload in 60s")
            time.sleep(2)


# ── Phase: 507 overlay (arca-3 on a tiny tmpfs) ───────────────────────────────

@pytest.mark.cluster_full
def test_topology_reports_cluster_size_and_no_unreached_member():
    """All 3 up: /admin/cluster names the configured size and no unreached seed."""
    data = _admin_get(NODES[1], "/admin/cluster")
    assert data["cluster_size"] == 3
    assert "unreached_endpoints" not in data  # omitted when empty
    assert len(data["nodes"]) == 3


# Seed endpoints of the compose cluster (docker/cluster/config.toml), as the
# membership manager normalizes them.
SEED_ENDPOINTS = {f"http://arca-{n}-cluster:9000" for n in (1, 2, 3)}


@pytest.mark.cluster_restarted_alone
def test_restarted_node_alone_lists_unreached_members():
    """Node 1 restarted while 2 and 3 are down: they are unreached seeds.

    Membership is in memory, so the restarted node does not know the two
    members' identities. /admin/cluster must still say the cluster has 3
    members (`cluster_size`) and list the two seeds that never answered, so the
    console shows "1 / 3 online" next to the closed write gate, not "1 / 1".
    """
    deadline = time.time() + 30
    data = {}
    while time.time() < deadline:
        data = _admin_get(NODES[1], "/admin/cluster")
        if len(data.get("unreached_endpoints", [])) == 2:
            break
        time.sleep(1)
    assert data["cluster_size"] == 3
    assert data["live_node_count"] == 1
    assert data["has_write_quorum"] is False
    assert len(data["nodes"]) == 1, "only this node is known by identity"
    own = data["nodes"][0]["endpoint"]
    assert set(data.get("unreached_endpoints", [])) == SEED_ENDPOINTS - {own}


@pytest.mark.cluster_insufficient_storage
def test_put_exceeding_smallest_node_is_rejected():
    """A PUT larger than the smallest node's free space is refused with 507.

    Cluster capacity is bounded by the smallest node (full replication), so even
    though arca-1/arca-2 have plenty of room, arca-3's tiny tmpfs caps it.
    """
    big_size = 50 * 1024 * 1024  # 50 MiB — far larger than arca-3's 16 MiB tmpfs
    # Wait until arca-3 is alive in the topology AND its tiny free space has
    # gossiped into the cluster minimum: the guard takes the min over LIVE
    # nodes, so checking the free-space number alone can race arca-3's
    # incorporation (its stats are cleared while it is considered dead).
    deadline = time.time() + 45
    while time.time() < deadline:
        data = _admin_get(NODES[1], "/admin/cluster")
        avail = data.get("disk_available_bytes")
        if data.get("live_node_count") == 3 and avail is not None and avail < big_size:
            break
        time.sleep(2)
    else:
        pytest.fail(
            "cluster min free space never dropped below the test object size "
            "with all 3 nodes alive"
        )

    lb = _s3(LB)
    bucket = f"cl-507-{uuid.uuid4().hex[:10]}"
    _ensure_bucket(lb, bucket)
    # Sanity: a small object still succeeds (the guard is size-based, not blanket).
    lb.put_object(Bucket=bucket, Key="small", Body=b"hello")
    big = b"\0" * big_size
    with pytest.raises(ClientError) as exc:
        lb.put_object(Bucket=bucket, Key="big", Body=big)
    assert _status_code(exc.value) == 507
    assert exc.value.response["Error"]["Code"] == "InsufficientStorage"


# ── Phase: drift overlay (arca-3 with a mismatched secret) ────────────────────

@pytest.mark.cluster_config_drift
def test_config_drift_is_detected():
    """A node started with a different secret is flagged on /admin/cluster."""
    # Poll an aligned node until it observes the mismatch (health gossip interval
    # is a few seconds in the test config).
    deadline = time.time() + 45
    data = None
    while time.time() < deadline:
        data = _admin_get(NODES[1], "/admin/cluster")
        if data.get("config_aligned") is False:
            break
        time.sleep(2)
    assert data is not None and data.get("config_aligned") is False, (
        f"expected config_aligned=False, got: {data}"
    )
    # Exactly the drifted node reports config_ok=False — and, with a different
    # secret, it cannot answer the authenticated ping either (decision H12).
    bad = [n for n in data["nodes"] if n.get("config_ok") is False]
    assert len(bad) >= 1, f"expected at least one node with config_ok=False: {data['nodes']}"
    assert all(n.get("authenticated") is False for n in bad), (
        f"a drifted-secret node must not be authenticated: {bad}"
    )


@pytest.mark.cluster_config_drift
def test_quorum_holds_with_one_drifted_node():
    """One drifted node of three does NOT break the quorum (decision H7): the
    two aligned nodes still are 2 eligible >= write_quorum 2, so writes succeed —
    while the drifted node is excluded from the count and the fan-out."""
    # Wait until node 1 sees the drift (so we measure the post-exclusion state,
    # not a not-yet-noticed one) and reports exactly 2 eligible nodes.
    deadline = time.time() + 45
    data = None
    while time.time() < deadline:
        data = _admin_get(NODES[1], "/admin/cluster")
        if data.get("config_aligned") is False and data.get("eligible_node_count") == 2:
            break
        time.sleep(2)
    assert data is not None and data.get("eligible_node_count") == 2, (
        f"expected 2 eligible nodes (drifted one excluded), got: {data}"
    )
    assert data.get("has_write_quorum") is True, f"quorum must hold with 2/3 aligned: {data}"

    node1 = _s3(NODES[1])
    _ensure_bucket(node1, DRIFT_BUCKET)
    node1.put_object(Bucket=DRIFT_BUCKET, Key=DRIFT_KEY, Body=DRIFT_BODY)
    assert node1.get_object(Bucket=DRIFT_BUCKET, Key=DRIFT_KEY)["Body"].read() == DRIFT_BODY


# ── Phase: drift-majority overlay (arca-2 AND arca-3 each with its own secret) ─

@pytest.mark.cluster_config_drift_majority
def test_writes_refused_with_drifted_majority():
    """With 2 of 3 nodes drifted (each with a DIFFERENT wrong secret), the
    aligned node alone is 1 eligible < write_quorum 2: it must refuse writes
    with 503 even though all three processes are alive — a drifted node must
    not sustain a quorum it cannot correctly participate in (decisions
    H7/H12)."""
    deadline = time.time() + 60
    data = None
    while time.time() < deadline:
        data = _admin_get(NODES[1], "/admin/cluster")
        bad = [n for n in data.get("nodes", []) if n.get("config_ok") is False]
        if len(bad) >= 2 and data.get("eligible_node_count") == 1:
            break
        time.sleep(2)
    assert data is not None and data.get("eligible_node_count") == 1, (
        f"expected both drifted nodes excluded (1 eligible), got: {data}"
    )
    assert data.get("live_node_count") == 3, (
        f"all three processes are alive (drift is not death): {data}"
    )
    assert data.get("has_write_quorum") is False, f"no quorum from drifted nodes: {data}"

    node1 = _s3(NODES[1])
    # Data plane: the object write is refused.
    with pytest.raises(ClientError) as exc:
        node1.put_object(Bucket=DRIFT_BUCKET, Key="drift-majority-write", Body=b"x")
    assert _status_code(exc.value) == 503
    assert exc.value.response["Error"]["Code"] == "ServiceUnavailable"

    # Control plane: bucket creation is gated by the same quorum.
    with pytest.raises(ClientError) as exc:
        node1.create_bucket(Bucket="cluster-drift-majority-new")
    assert _status_code(exc.value) == 503

    # Reads stay un-gated: the object seeded in the one-drifted sub-phase
    # (same volumes — only arca-2 was recreated) is still served.
    body = node1.get_object(Bucket=DRIFT_BUCKET, Key=DRIFT_KEY)["Body"].read()
    assert body == DRIFT_BODY


# ── Phase: quorum mode under a REAL network partition (arca-3 isolated) ───────
#
# Unlike the stop/start phases, `bin/cluster partition 3` leaves the arca-3
# process ALIVE and severs only the cluster network — the case the consistency
# modes exist for. This runner keeps reaching it over the mgmt network.


@pytest.mark.cluster_partition_before
def test_seed_object_before_partition():
    """Seed a bucket + object on all nodes; the partition assertions read them."""
    lb = _s3(LB)
    _ensure_bucket(lb, PARTITION_BUCKET)
    lb.put_object(Bucket=PARTITION_BUCKET, Key=PARTITION_READ_KEY, Body=PARTITION_READ_BODY)
    for n in (1, 2, 3):
        _wait_object(_s3(NODES[n]), PARTITION_BUCKET, PARTITION_READ_KEY, PARTITION_READ_BODY, timeout=30)


@pytest.mark.cluster_partition_minority
def test_isolated_node_refuses_writes():
    """The isolated node refuses writes with 503 — even before its membership
    notices the partition, the missing fan-out ACKs close the window (write
    quorum, decision H1)."""
    node3 = _s3(NODES[3])
    with pytest.raises(ClientError) as exc:
        node3.put_object(Bucket=PARTITION_BUCKET, Key="isolated-write", Body=b"x")
    assert _status_code(exc.value) == 503
    assert exc.value.response["Error"]["Code"] == "ServiceUnavailable"


@pytest.mark.cluster_partition_minority
def test_isolated_node_still_serves_reads():
    """Reads are never quorum-gated: the isolated node serves what it has."""
    node3 = _s3(NODES[3])
    body = node3.get_object(Bucket=PARTITION_BUCKET, Key=PARTITION_READ_KEY)["Body"].read()
    assert body == PARTITION_READ_BODY


@pytest.mark.cluster_partition_minority
def test_majority_side_still_writes():
    """The 2-node side keeps quorum: writes succeed and replicate within it."""
    node1 = _s3(NODES[1])
    node1.put_object(
        Bucket=PARTITION_BUCKET, Key=PARTITION_MAJORITY_KEY, Body=PARTITION_MAJORITY_BODY
    )
    for n in (1, 2):
        _wait_object(
            _s3(NODES[n]), PARTITION_BUCKET, PARTITION_MAJORITY_KEY,
            PARTITION_MAJORITY_BODY, timeout=30,
        )


@pytest.mark.cluster_partition_healed
def test_partition_write_converges_on_healed_node():
    """After heal, anti-entropy delivers the majority-side write to arca-3."""
    _wait_object(
        _s3(NODES[3]), PARTITION_BUCKET, PARTITION_MAJORITY_KEY,
        PARTITION_MAJORITY_BODY, timeout=90,
    )


@pytest.mark.cluster_partition_healed
def test_healed_node_accepts_writes_again():
    """arca-3 regains the quorum after heal and accepts writes again (its own
    membership view may lag a few health ticks, hence the PUT poll)."""
    node3 = _s3(NODES[3])
    body = b"written on node 3 after the partition healed"
    _wait_put(node3, PARTITION_BUCKET, "post-heal-write", body, timeout=60)
    assert node3.get_object(Bucket=PARTITION_BUCKET, Key="post-heal-write")["Body"].read() == body


# ── Phase: available mode (AP overlay on all 3 nodes) ─────────────────────────


@pytest.mark.cluster_available_full
def test_available_seed_replicates_everywhere():
    """Bucket + object seeded via the LB land on all 3 nodes (as in quorum)."""
    lb = _s3(LB)
    _ensure_bucket(lb, AVAIL_BUCKET)
    lb.put_object(Bucket=AVAIL_BUCKET, Key=AVAIL_SEED_KEY, Body=AVAIL_SEED_BODY)
    for n in (1, 2, 3):
        _wait_object(_s3(NODES[n]), AVAIL_BUCKET, AVAIL_SEED_KEY, AVAIL_SEED_BODY, timeout=30)


@pytest.mark.cluster_available_split
def test_both_sides_accept_writes_to_the_same_key():
    """During the partition BOTH sides accept a write to the same key (AP mode
    never gates on quorum). Isolated side first, majority side last: LWW must
    later keep the majority-side value as the single winner."""
    _s3(NODES[3]).put_object(Bucket=AVAIL_BUCKET, Key=AVAIL_LWW_KEY, Body=AVAIL_LWW_LOSER)
    # Strictly later wall-clock timestamp (the containers share the host clock).
    time.sleep(2)
    _s3(NODES[1]).put_object(Bucket=AVAIL_BUCKET, Key=AVAIL_LWW_KEY, Body=AVAIL_LWW_WINNER)
    # While split, each side holds its own value; convergence is asserted post-heal.
    assert _s3(NODES[3]).get_object(Bucket=AVAIL_BUCKET, Key=AVAIL_LWW_KEY)["Body"].read() == AVAIL_LWW_LOSER
    assert _s3(NODES[1]).get_object(Bucket=AVAIL_BUCKET, Key=AVAIL_LWW_KEY)["Body"].read() == AVAIL_LWW_WINNER


@pytest.mark.cluster_available_converged
def test_lww_winner_survives_everywhere():
    """After heal a single LWW winner remains on every node; the losing write
    disappears without any error ever surfacing to the client that made it."""
    for n in (1, 2, 3):
        _wait_object(_s3(NODES[n]), AVAIL_BUCKET, AVAIL_LWW_KEY, AVAIL_LWW_WINNER, timeout=90)


@pytest.mark.cluster_available_minority
def test_available_minority_still_writable():
    """With 2 of 3 nodes stopped, available mode still accepts writes — the
    same 1/3 topology where quorum mode returns 503 (the one-third phase)."""
    node1 = _s3(NODES[1])
    body = b"accepted with two nodes down (available mode)"
    node1.put_object(Bucket=AVAIL_BUCKET, Key="minority-write", Body=body)
    assert node1.get_object(Bucket=AVAIL_BUCKET, Key="minority-write")["Body"].read() == body


# ── Phase: worker-leader gate (decision H5) ───────────────────────────────────
#
# The lifecycle evaluator is a cluster-singleton: only the node with the lowest
# node_id among the ELIGIBLE nodes runs the tick. The cluster configs set
# [lifecycle] interval_seconds = 5 so an expiry is observable within seconds.
# The runner stops the leader container between the two sub-phases (it finds it
# via /admin/health?verbose=1 → .cluster.worker_leader).

LEADER_BUCKET = "cluster-leader-lifecycle"
LEADER_KEY_FULL = "expires-with-all-nodes-up"
LEADER_KEY_FAILOVER = "expires-after-leader-failover"
# Any past date makes the rule expire immediately (Days: 0 is rejected).
LEADER_EXPIRE_DATE = "2020-01-01T00:00:00Z"


def _verbose_health(endpoint):
    """The /admin/health?verbose=1 JSON, or None if the node is unreachable."""
    try:
        resp = requests.get(f"{endpoint}/admin/health?verbose=1", timeout=5)
        resp.raise_for_status()
        return resp.json()
    except requests.RequestException:
        return None


def _leader_claims():
    """Maps node number → worker_leader claim, for the reachable nodes only."""
    claims = {}
    for n, endpoint in NODES.items():
        health = _verbose_health(endpoint)
        if health is not None and health.get("cluster"):
            claims[n] = health["cluster"]["worker_leader"]
    return claims


def _expiry_audit_count(key):
    """Total Lifecycle::ExpireObject audit entries for `key` across the
    reachable nodes. The audit log is node-local and the expiring node is the
    only one that writes the entry (peers apply the replicated delete without
    auditing), so this counts how many nodes ran the expiry.

    The `::` in the operation value MUST be pre-encoded: SigV4 signs the
    canonical (percent-encoded) query, so a raw `:` sent on the wire makes the
    server compute a different canonical string -> SignatureDoesNotMatch."""
    total = 0
    for endpoint in NODES.values():
        try:
            page = _admin_get(
                endpoint,
                "/admin/audit?operation=Lifecycle%3A%3AExpireObject"
                f"&bucket={LEADER_BUCKET}&limit=1000",
            )
        except (requests.ConnectionError, requests.Timeout):
            continue  # a stopped node has no audit log to count
        total += sum(1 for e in page["entries"] if e.get("key") == key)
    return total


def _assert_exactly_one_expiry(key):
    """The audit entry lands right AFTER the replicated delete, so poll for it;
    then re-check after a full lifecycle interval, so a second node expiring on
    its own tick (a broken gate) is caught rather than raced past."""
    deadline = time.time() + 15
    while time.time() < deadline and _expiry_audit_count(key) < 1:
        time.sleep(1)
    count = _expiry_audit_count(key)
    assert count == 1, f"expected exactly one expiry audit entry, got {count}"
    time.sleep(7)  # > the 5s [lifecycle] interval of the test configs
    count = _expiry_audit_count(key)
    assert count == 1, f"a second node also expired {key}: {count} audit entries"


def _put_and_wait_expiry(key):
    """PUT an object into the lifecycle bucket via a live node, then poll until
    the (already-past-date) rule expires it everywhere that is reachable."""
    live = [n for n, h in ((n, _verbose_health(e)) for n, e in NODES.items()) if h]
    assert live, "no reachable node"
    client = _s3(NODES[live[0]])
    _wait_put(client, LEADER_BUCKET, key, b"doomed by the lifecycle rule")

    deadline = time.time() + 60
    while time.time() < deadline:
        gone = True
        for n in live:
            try:
                _s3(NODES[n]).head_object(Bucket=LEADER_BUCKET, Key=key)
                gone = False
            except ClientError as e:
                if _status_code(e) != 404:
                    gone = False
        if gone:
            return
        time.sleep(2)
    pytest.fail(f"{LEADER_BUCKET}/{key} was not expired within 60s")


@pytest.mark.cluster_leader_full
def test_exactly_one_worker_leader():
    """With all 3 nodes up and eligible, exactly one claims the worker-leader
    role, and it is the node with the lowest node_id."""
    claims = _leader_claims()
    assert len(claims) == 3, f"expected 3 reachable nodes, got {claims}"
    leaders = [n for n, is_leader in claims.items() if is_leader]
    assert len(leaders) == 1, f"expected exactly one leader, got {claims}"

    node_ids = {
        n: _verbose_health(e)["cluster"]["node_id"] for n, e in NODES.items()
    }
    assert node_ids[leaders[0]] == min(node_ids.values()), (
        f"leader {leaders[0]} should hold the lowest node_id: {node_ids}"
    )


@pytest.mark.cluster_leader_full
def test_lifecycle_expiry_happens_exactly_once():
    """An already-expired lifecycle rule deletes the object ONCE cluster-wide:
    only the leader evaluates the rule (its audit log records the expiry), and
    its delete replicates to the peers without further evaluation."""
    lb = _s3(LB)
    _ensure_bucket(lb, LEADER_BUCKET)
    lb.put_bucket_lifecycle_configuration(
        Bucket=LEADER_BUCKET,
        LifecycleConfiguration={
            "Rules": [
                {
                    "ID": "expire-immediately",
                    "Status": "Enabled",
                    "Filter": {"Prefix": ""},
                    "Expiration": {"Date": LEADER_EXPIRE_DATE},
                }
            ]
        },
    )
    _put_and_wait_expiry(LEADER_KEY_FULL)
    _assert_exactly_one_expiry(LEADER_KEY_FULL)


@pytest.mark.cluster_leader_failover
def test_new_leader_elected_after_leader_stop():
    """With the previous leader stopped, exactly one of the survivors takes
    the role (the next-lowest eligible node_id) at its membership tick."""
    claims = _leader_claims()
    assert len(claims) == 2, f"expected 2 reachable nodes, got {claims}"
    leaders = [n for n, is_leader in claims.items() if is_leader]
    assert len(leaders) == 1, f"expected exactly one leader, got {claims}"


@pytest.mark.cluster_leader_failover
def test_failover_expiry_happens_exactly_once():
    """The lifecycle singleton keeps working after the leader is gone: a new
    object in the same (already-configured) bucket is expired exactly once,
    by the new leader."""
    _put_and_wait_expiry(LEADER_KEY_FAILOVER)
    _assert_exactly_one_expiry(LEADER_KEY_FAILOVER)


# ── Phase: syncing readiness gate ─────────────────────────────────────────────
#
# A node returning from downtime must not serve stale 404s/partial listings:
# /admin/health answers 503 {"status":"syncing"} until its first anti-entropy
# pass toward every eligible peer completes, so the LB keeps it out of rotation
# exactly while it could give wrong answers. The runner restarts arca-3 and
# starts this sub-phase IMMEDIATELY (no wait_live), so the polling below can
# observe the syncing window (membership 3s + anti-entropy tick 5s in the test
# configs) before it closes.

SYNC_BUCKET = "cluster-syncing"
SYNC_SEED_KEY = "seeded-before-downtime"
SYNC_SEED_BODY = b"seeded on all three nodes before the downtime"
SYNC_CATCHUP_KEY = "written-while-node-3-was-down"
SYNC_CATCHUP_BODY = b"node 3 must already hold this when its health turns 200"


@pytest.mark.cluster_syncing_seed
def test_syncing_seed_data_on_all_nodes():
    """Seed an object with all 3 nodes up; verify it reached node 3."""
    lb = _s3(LB)
    _ensure_bucket(lb, SYNC_BUCKET)
    lb.put_object(Bucket=SYNC_BUCKET, Key=SYNC_SEED_KEY, Body=SYNC_SEED_BODY)
    _wait_object(_s3(NODES[3]), SYNC_BUCKET, SYNC_SEED_KEY, SYNC_SEED_BODY)


@pytest.mark.cluster_syncing_while_down
def test_syncing_write_catchup_data_while_node_down():
    """With node 3 down, write the object it will have to catch up on."""
    lb = _s3(LB)
    lb.put_object(Bucket=SYNC_BUCKET, Key=SYNC_CATCHUP_KEY, Body=SYNC_CATCHUP_BODY)
    assert (
        lb.get_object(Bucket=SYNC_BUCKET, Key=SYNC_CATCHUP_KEY)["Body"].read()
        == SYNC_CATCHUP_BODY
    )


@pytest.mark.cluster_syncing_readiness
def test_restarted_node_syncs_before_reporting_ready():
    """From the instant node 3 restarts: every health answer before the first
    200 must be a 503 "syncing" (with the Retry-After hint), the verbose
    health must stay inspectable (200) meanwhile, and the moment the plain
    health turns 200 the catch-up object must ALREADY be readable on the node
    — readiness implies correctness, not just liveness."""
    deadline = time.time() + 120
    saw_syncing = False
    ready = False
    while time.time() < deadline:
        try:
            resp = requests.get(f"{NODES[3]}/admin/health", timeout=2)
        except requests.RequestException:
            time.sleep(0.2)  # still booting — connection errors are fine
            continue
        if resp.status_code == 200:
            ready = True
            break
        assert resp.status_code == 503, f"unexpected health status {resp.status_code}"
        body = resp.json()
        assert body.get("status") == "syncing", f"unexpected 503 body: {body}"
        assert resp.headers.get("Retry-After") == "5", "retriable 503 must hint a delay"
        if not saw_syncing:
            saw_syncing = True
            # The verbose health never 503s: an operator/console can always
            # inspect the node; the status field carries the state.
            verbose = _verbose_health(NODES[3])
            assert verbose is not None and verbose["status"] == "syncing"
            assert verbose["cluster"]["syncing"] is True
        time.sleep(0.2)
    assert ready, "node 3 never reported ready within 120s"
    assert saw_syncing, "the syncing window was never observed (raced past it?)"

    # Readiness implies correctness: the data written during the downtime is
    # already there the moment the health says ok — no polling allowed here.
    node3 = _s3(NODES[3])
    assert (
        node3.get_object(Bucket=SYNC_BUCKET, Key=SYNC_CATCHUP_KEY)["Body"].read()
        == SYNC_CATCHUP_BODY
    )
    assert (
        node3.get_object(Bucket=SYNC_BUCKET, Key=SYNC_SEED_KEY)["Body"].read()
        == SYNC_SEED_BODY
    )

    # The admin topology now reports the sync state: not syncing, first pass
    # done toward every peer, per-peer cursors exposed (the lag is visible).
    cluster = _admin_get(NODES[3], "/admin/cluster")
    assert cluster["syncing"] is False
    peer_syncs = [n["sync"] for n in cluster["nodes"] if not n["local"]]
    assert peer_syncs, "expected per-peer sync detail in /admin/cluster"
    for sync in peer_syncs:
        assert sync["first_pass_done"] is True
        assert sync["skipped_entries"] == 0
        assert "hwm" in sync


# ── Phase: per-node admin views (decision H9) ─────────────────────────────────
#
# The audit log, metrics history, notification event log, and replication
# journal are strictly NODE-LOCAL (each node records what IT served). Behind
# the LB the console cannot choose which node answers, so those endpoints
# accept `?node=<node_id>` (server-side proxy to that peer over the signed
# cluster transport) and `?node=all` (parallel fan-out to every eligible node,
# rows merged newest-first and labeled with their source node). Only ELIGIBLE
# peers are valid targets, consistent with every other decision H12 gate.

NODEVIEW_BUCKET_PREFIX = "cluster-nodeview"
NODEVIEW_FAMILIES = [
    "/admin/audit",
    "/admin/metrics/history",
    "/admin/notifications/events",
    "/admin/replication/journal",
]


def _admin_get_status(endpoint, path):
    """Signed (SigV4) GET against an /admin/* endpoint, returning
    (status_code, parsed JSON) WITHOUT raising on non-2xx."""
    url = f"{endpoint}{path}"
    req = AWSRequest(method="GET", url=url, data="")
    S3SigV4Auth(Credentials(ACCESS_KEY, SECRET_KEY), "s3", REGION).add_auth(req)
    resp = requests.get(url, headers=dict(req.headers), timeout=10)
    return resp.status_code, resp.json()


def _node_id_of(n):
    """The persistent node_id of cluster node `n` (asked directly)."""
    return _admin_get(NODES[n], "/admin/cluster")["node_id"]


def _audit_creates(entries, bucket):
    """The CreateBucket audit rows for `bucket` among `entries`."""
    return [
        e
        for e in entries
        if e.get("operation") == "CreateBucket" and e.get("bucket") == bucket
    ]


@pytest.mark.cluster_node_views_full
def test_node_views_seed_distinct_audit_trails():
    """Create a distinct bucket via each node DIRECTLY: the bucket itself
    replicates cluster-wide (control plane), but the CreateBucket AUDIT row
    stays only on the node that served the request — the per-node views below
    rely on exactly this asymmetry."""
    for n, endpoint in NODES.items():
        _s3(endpoint).create_bucket(Bucket=f"{NODEVIEW_BUCKET_PREFIX}-{n}")
    # Each node's own audit log must hold its own create (batched writer —
    # poll briefly) and the buckets must exist everywhere.
    for n, endpoint in NODES.items():
        deadline = time.time() + 10
        while time.time() < deadline:
            page = _admin_get(endpoint, "/admin/audit?limit=1000")
            if _audit_creates(page["entries"], f"{NODEVIEW_BUCKET_PREFIX}-{n}"):
                break
            time.sleep(0.5)
        else:
            raise AssertionError(f"node {n} never audited its own CreateBucket")


@pytest.mark.cluster_node_views_full
def test_node_view_proxies_to_specific_peer():
    """?node=<peer id> on node 1 returns THAT node's audit log: it contains the
    create the peer served and NOT the one node 1 served (audit is node-local,
    so presence of the wrong row would mean the proxy did not really leave
    this node)."""
    for n in (2, 3):
        peer_id = _node_id_of(n)
        page = _admin_get(NODES[1], f"/admin/audit?limit=1000&node={peer_id}")
        assert page["node"] == peer_id
        assert _audit_creates(page["entries"], f"{NODEVIEW_BUCKET_PREFIX}-{n}"), (
            f"node {n}'s own CreateBucket missing from its proxied audit page"
        )
        assert not _audit_creates(page["entries"], f"{NODEVIEW_BUCKET_PREFIX}-1"), (
            "a row audited on node 1 leaked into a page proxied from a peer"
        )


@pytest.mark.cluster_node_views_full
def test_node_view_self_id_is_served_locally():
    """?node=<own id> short-circuits to the local page (labeled with the id)."""
    self_id = _node_id_of(1)
    page = _admin_get(NODES[1], f"/admin/audit?limit=1000&node={self_id}")
    assert page["node"] == self_id
    assert _audit_creates(page["entries"], f"{NODEVIEW_BUCKET_PREFIX}-1")


@pytest.mark.cluster_node_views_full
def test_node_view_merged_all_nodes():
    """?node=all merges every node's page: one source per node (no errors),
    every row labeled with its node, rows ordered newest-first, and the three
    per-node CreateBucket rows all present with the right labels."""
    ids = {n: _node_id_of(n) for n in NODES}
    page = _admin_get(NODES[1], "/admin/audit?limit=1000&node=all")
    assert page["node"] == "all"
    sources = {s["node_id"]: s for s in page["sources"]}
    assert set(sources) == set(ids.values()), f"expected 3 sources, got {sources}"
    assert not any("error" in s for s in sources.values())

    entries = page["entries"]
    assert all(e.get("node") for e in entries), "merged rows must carry a node label"
    stamps = [e["timestamp"] for e in entries]
    assert stamps == sorted(stamps, reverse=True), "merged rows must be newest-first"
    for n, node_id in ids.items():
        creates = _audit_creates(entries, f"{NODEVIEW_BUCKET_PREFIX}-{n}")
        assert creates, f"merged view is missing node {n}'s CreateBucket"
        assert all(e["node"] == node_id for e in creates)


@pytest.mark.cluster_node_views_full
def test_node_view_unknown_node_is_404():
    status, body = _admin_get_status(NODES[1], "/admin/audit?node=no-such-node")
    assert status == 404, f"expected 404 for an unknown node, got {status}: {body}"


@pytest.mark.cluster_node_views_full
def test_node_view_all_families_proxy():
    """All four node-local families answer a proxied ?node=<peer id> query with
    the peer's label (metrics history and the event/journal lists may be empty
    here — the mechanics, not the content, are under test)."""
    peer_id = _node_id_of(2)
    for path in NODEVIEW_FAMILIES:
        page = _admin_get(NODES[1], f"{path}?node={peer_id}")
        assert page["node"] == peer_id, f"{path} did not label its source node"


@pytest.mark.cluster_node_views_degraded
def test_node_view_dead_peer_is_unavailable():
    """A stopped node is no longer an eligible target: ?node=<its id> answers
    503 with a clear message instead of hanging on a dead endpoint."""
    cluster = _admin_get(NODES[1], "/admin/cluster")
    dead = [n["node_id"] for n in cluster["nodes"] if not n["alive"]]
    assert dead, "expected node 3 to be seen as dead"
    status, body = _admin_get_status(NODES[1], f"/admin/audit?node={dead[0]}")
    assert status == 503, f"expected 503 for a dead node, got {status}: {body}"
    assert "eligible" in body.get("message", ""), f"unhelpful error: {body}"


@pytest.mark.cluster_node_views_degraded
def test_node_view_merged_shrinks_to_eligible_nodes():
    """?node=all with node 3 down merges the two eligible nodes — the dead one
    is excluded from the fan-out (it could only time out), not reported as an
    error source."""
    page = _admin_get(NODES[1], "/admin/audit?limit=1000&node=all")
    sources = {s["node_id"]: s for s in page["sources"]}
    assert len(sources) == 2, f"expected 2 sources with node 3 down, got {sources}"
    assert not any("error" in s for s in sources.values())
    # Both surviving nodes' seed rows are still in the merged page.
    for n in (1, 2):
        assert _audit_creates(page["entries"], f"{NODEVIEW_BUCKET_PREFIX}-{n}")


# ── Phase: write-aware health (asserted inside existing phases A and C) ───────

@pytest.mark.cluster_full
def test_writable_health_is_ok_with_full_cluster():
    """`?writable=1`: with the write gate open, the write-aware
    health answers 200 on every node — a write pool would route to all of them."""
    for n in (1, 2, 3):
        resp = requests.get(f"{NODES[n]}/admin/health?writable=1", timeout=5)
        assert resp.status_code == 200, f"node {n}: {resp.status_code} {resp.text}"
        assert resp.json()["status"] == "ok"


@pytest.mark.cluster_one_third
def test_writable_health_reports_read_only_without_quorum():
    """With 1 of 3 nodes up the survivor still answers 200 on the plain health
    (it serves reads) but 503 `read_only` on `?writable=1`: a write pool drops
    it while the default pool keeps it."""
    plain = requests.get(f"{NODES[1]}/admin/health", timeout=5)
    assert plain.status_code == 200, f"plain health: {plain.status_code} {plain.text}"

    resp = requests.get(f"{NODES[1]}/admin/health?writable=1", timeout=5)
    assert resp.status_code == 503, f"writable health: {resp.status_code} {resp.text}"
    assert resp.json()["status"] == "read_only"
    assert resp.headers.get("Retry-After") == "5", "retriable 503 must hint a delay"


# ── Phase: proactive blob repair ──────────────────────────────────────────────
#
# Runs on a FRESH cluster (gc overlay) so the repair-seed object owns the only
# payload file under blobs/. The runner then deletes that file from node 3's
# volume and polls — shell-side, via a throwaway container on the same volume —
# until the proactive repair sweep restores it WITHOUT any client GET (a GET
# would trigger the lazy read-repair and mask the sweep under test).

REPAIR_BUCKET = "cluster-repair"
REPAIR_KEY = "repair/target.bin"
REPAIR_BODY = uuid.UUID("8e9b2f6a-1c4d-4e0f-9a37-5b6c7d8e9f01").bytes * 8192  # 128 KiB


@pytest.mark.cluster_blob_repair_seed
def test_blob_repair_seed_object_everywhere():
    """Seed the repair guinea pig and prove every node holds it before the
    runner deletes node 3's copy of the payload file."""
    lb = _s3(LB)
    _ensure_bucket(lb, REPAIR_BUCKET)
    lb.put_object(Bucket=REPAIR_BUCKET, Key=REPAIR_KEY, Body=REPAIR_BODY)
    for n in (1, 2, 3):
        _wait_object(_s3(NODES[n]), REPAIR_BUCKET, REPAIR_KEY, REPAIR_BODY, timeout=30)


@pytest.mark.cluster_blob_repair_verify
def test_repaired_blob_serves_intact_bytes():
    """After the runner observed the payload file restored on disk (the actual
    proactive-repair assertion — file presence without any GET), the object
    must serve the original bytes from node 3."""
    node3 = _s3(NODES[3])
    body = node3.get_object(Bucket=REPAIR_BUCKET, Key=REPAIR_KEY)["Body"].read()
    assert body == REPAIR_BODY


# ── Phase: tombstone-GC liveness guard ────────────────────────────────────────
#
# Same fresh cluster, gc overlay (`tombstone_grace_seconds = 20`). An object is
# deleted while node 3 is down; once node 3 has been unseen beyond the grace,
# the survivors must SKIP tombstone GC (flag on /admin/cluster) so the
# deletion is still there for node 3 to learn at re-entry — the resurrection
# the guard exists to prevent.

GC_BUCKET = "cluster-gc"
GC_KEY = "gc/victim"
GC_BODY = b"deleted while node 3 is down; must NOT resurrect at its re-entry"


def _wait_gc_blocked(node, expected, timeout=60):
    """Poll a node's /admin/cluster until tombstone_gc_blocked == expected."""
    deadline = time.time() + timeout
    last = None
    while time.time() < deadline:
        last = _admin_get(NODES[node], "/admin/cluster")["tombstone_gc_blocked"]
        if last is expected:
            return
        time.sleep(2)
    pytest.fail(f"node {node}: tombstone_gc_blocked stayed {last}, wanted {expected}")


@pytest.mark.cluster_gc_seed
def test_gc_seed_object_everywhere():
    """Seed the GC guinea pig on all 3 nodes; with everyone live the guard is idle."""
    lb = _s3(LB)
    _ensure_bucket(lb, GC_BUCKET)
    lb.put_object(Bucket=GC_BUCKET, Key=GC_KEY, Body=GC_BODY)
    for n in (1, 2, 3):
        _wait_object(_s3(NODES[n]), GC_BUCKET, GC_KEY, GC_BODY, timeout=30)
    assert _admin_get(NODES[1], "/admin/cluster")["tombstone_gc_blocked"] is False


@pytest.mark.cluster_gc_blocked
def test_gc_blocked_while_peer_unseen_beyond_grace():
    """With node 3 down, delete the object (tombstone recorded on the
    survivors), then outwait the 20s grace: both survivors must raise
    `tombstone_gc_blocked` — the purge is skipped, the tombstone retained."""
    lb = _s3(LB)
    lb.delete_object(Bucket=GC_BUCKET, Key=GC_KEY)
    with pytest.raises(ClientError) as exc:
        lb.get_object(Bucket=GC_BUCKET, Key=GC_KEY)
    assert _status_code(exc.value) == 404

    # The flag flips once node 3 has been unseen for > tombstone_grace_seconds
    # (20s) and the next anti-entropy tick (5s) evaluates the guard.
    for n in (1, 2):
        _wait_gc_blocked(n, True)


@pytest.mark.cluster_gc_recovered
def test_deletion_not_resurrected_on_returned_node():
    """Node 3 is back: it must LEARN the deletion (the retained tombstone) —
    the object stays gone on every node — and, with all peers seen again, the
    guard must release the GC."""
    # Node 3 returns knowing the object: poll until the tombstone lands there.
    node3 = _s3(NODES[3])
    deadline = time.time() + 90
    gone = False
    while time.time() < deadline:
        try:
            node3.get_object(Bucket=GC_BUCKET, Key=GC_KEY)
        except ClientError as e:
            if _status_code(e) == 404:
                gone = True
                break
        time.sleep(2)
    assert gone, "node 3 still serves the deleted object (tombstone never arrived)"

    # No-resurrection is cluster-wide: after a couple of full anti-entropy
    # cycles (node 3's manifest has been re-pulled by the survivors) the
    # object must still be deleted EVERYWHERE.
    time.sleep(12)
    for n in (1, 2, 3):
        with pytest.raises(ClientError) as exc:
            _s3(NODES[n]).get_object(Bucket=GC_BUCKET, Key=GC_KEY)
        assert _status_code(exc.value) == 404, f"object resurrected on node {n}"

    # Everyone is seen again: the guard releases and GC may purge.
    for n in (1, 2):
        _wait_gc_blocked(n, False)

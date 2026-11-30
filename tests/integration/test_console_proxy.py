"""Console proxy mode: the console's nginx forwarding /arca-api/ to Arca.

In proxy mode the browser sends every request to <console>/arca-api/<path>
but signs it for Arca's internal URL (ARCA_UPSTREAM): nginx strips the prefix,
forwards the raw path and sends the upstream authority as Host, so the
signature Arca checks matches. These tests sign the same way the console does
(console/js/api.js) and send through the proxy.

Run by `bin/test console-proxy`, which sets:
- ARCA_CONSOLE_PROXY_URL      the console's origin, e.g. http://console:8080
- ARCA_CONSOLE_SIGN_ENDPOINT  the upstream the console signs for, e.g. http://arca:9000
- ARCA_ENDPOINT               Arca itself, to check what the proxy stored
Skipped otherwise, so a plain `bin/test integration` has nothing to ignore.
"""

import hashlib
import json
import os
import time
import uuid
from urllib.parse import quote

import pytest
import requests
from botocore.auth import S3SigV4Auth
from botocore.awsrequest import AWSRequest
from botocore.credentials import Credentials

PROXY = os.environ.get("ARCA_CONSOLE_PROXY_URL", "")
SIGN = os.environ.get("ARCA_CONSOLE_SIGN_ENDPOINT", "")
PREFIX = "/arca-api"
CA_BUNDLE = os.environ.get("AWS_CA_BUNDLE") or True

pytestmark = pytest.mark.skipif(
    not (PROXY and SIGN),
    reason="console proxy mode only (bin/test console-proxy)",
)

CREDS = Credentials(
    os.environ.get("AWS_ACCESS_KEY_ID", "AKIA5B6BSHJA8CIHZSVG"),
    os.environ.get("AWS_SECRET_ACCESS_KEY", "hQBDe6WnX9umjbSGCrld7YRUoYfaQUhUcJS/UAgv"),
)


def proxied(method, path, body=b"", query="", headers=None, unsigned_payload=False, stream=False,
            unsigned_headers=None):
    """Sign for SIGN + path, send to PROXY + /arca-api + path, as the console does.

    `path` is already percent-encoded: it is used verbatim in both URLs.
    `unsigned_headers` are added after signing (headers nginx rewrites).
    """
    suffix = path + ("?" + query if query else "")
    req = AWSRequest(method=method, url=SIGN + suffix, data=body, headers=dict(headers or {}))
    req.headers["x-amz-content-sha256"] = (
        "UNSIGNED-PAYLOAD" if unsigned_payload else hashlib.sha256(body).hexdigest()
    )
    S3SigV4Auth(CREDS, "s3", "us-east-1").add_auth(req)
    sent = {k: v for k, v in req.headers.items() if k.lower() != "host"}
    sent.update(unsigned_headers or {})
    return requests.request(
        method, PROXY + PREFIX + suffix, data=body, headers=sent, verify=CA_BUNDLE,
        stream=stream, timeout=60,
    )


def key_path(bucket, key):
    """Path-style URL path, encoded like the console (encodeURIComponent per segment)."""
    return "/" + quote(bucket, safe="") + "/" + "/".join(quote(s, safe="~") for s in key.split("/"))


@pytest.fixture
def bucket(s3_client):
    name = "console-proxy-" + uuid.uuid4().hex[:10]
    resp = proxied("PUT", "/" + name)
    assert resp.status_code == 200, resp.text
    yield name
    for page in s3_client.get_paginator("list_objects_v2").paginate(Bucket=name):
        for obj in page.get("Contents", []):
            s3_client.delete_object(Bucket=name, Key=obj["Key"])
    s3_client.delete_bucket(Bucket=name)


def test_health_is_reachable_unsigned():
    resp = requests.get(PROXY + PREFIX + "/admin/health", verify=CA_BUNDLE, timeout=10)
    assert resp.status_code == 200
    assert resp.json()["status"]


def test_admin_api_through_proxy():
    resp = proxied("GET", "/admin/me")
    assert resp.status_code == 200, resp.text
    assert "user" in resp.json()


def test_list_buckets_through_proxy(bucket):
    resp = proxied("GET", "/")
    assert resp.status_code == 200, resp.text
    assert f"<Name>{bucket}</Name>" in resp.text


def test_wrong_signature_is_refused():
    resp = proxied("GET", "/admin/me")
    assert resp.status_code == 200
    # Same request signed for another host: Arca sees the upstream Host.
    req = AWSRequest(method="GET", url="http://elsewhere:9000/admin/me")
    req.headers["x-amz-content-sha256"] = hashlib.sha256(b"").hexdigest()
    S3SigV4Auth(CREDS, "s3", "us-east-1").add_auth(req)
    sent = {k: v for k, v in req.headers.items() if k.lower() != "host"}
    bad = requests.get(PROXY + PREFIX + "/admin/me", headers=sent, verify=CA_BUNDLE, timeout=10)
    assert bad.status_code == 403


# Keys nginx would change if it forwarded the decoded $uri, or serve itself
# if a static-file location captured them.
TRICKY_KEYS = [
    "plain.txt",
    "with space.txt",
    "plus+sign.txt",
    "percent%25literal.txt",
    "unicodé/ключ/日本.txt",
    "nested/dir/file.txt",
    "script.js",
    "image.png",
    "favicon.ico",
    "index.html",
    "semi;colon=equals&amp.txt",
    "tilde~star*paren(1).txt",
]


@pytest.mark.parametrize("key", TRICKY_KEYS)
def test_tricky_keys_round_trip(bucket, s3_client, key):
    body = f"body of {key}".encode()
    put = proxied("PUT", key_path(bucket, key), body=body)
    assert put.status_code == 200, put.text
    # Stored under the exact key: checked against Arca directly.
    assert s3_client.get_object(Bucket=bucket, Key=key)["Body"].read() == body
    get = proxied("GET", key_path(bucket, key))
    assert get.status_code == 200, get.text
    assert get.content == body


def test_encoded_slash_reaches_arca_undecoded(bucket, s3_client):
    # %2F must reach Arca as sent: nginx decoding it would still store the
    # same key, but the canonical URI would differ and the signature fail.
    put = proxied("PUT", "/" + bucket + "/dir%2Ffile.txt", body=b"x")
    assert put.status_code == 200, put.text
    assert s3_client.head_object(Bucket=bucket, Key="dir/file.txt")["ContentLength"] == 1


def test_query_string_is_forwarded(bucket):
    for i in range(3):
        assert proxied("PUT", key_path(bucket, f"list/{i}"), body=b"x").status_code == 200
    resp = proxied("GET", "/" + bucket, query="list-type=2&max-keys=2&prefix=list%2F")
    assert resp.status_code == 200, resp.text
    assert resp.text.count("<Key>") == 2
    assert "<IsTruncated>true</IsTruncated>" in resp.text


def test_large_unsigned_payload_upload_and_streamed_download(bucket, s3_client):
    # Larger than nginx's default 1 MB client_max_body_size, sent like a
    # browser File (UNSIGNED-PAYLOAD).
    body = os.urandom(3 * 1024 * 1024 + 7)
    put = proxied("PUT", key_path(bucket, "big.bin"), body=body, unsigned_payload=True)
    assert put.status_code == 200, put.text
    assert s3_client.head_object(Bucket=bucket, Key="big.bin")["ContentLength"] == len(body)
    get = proxied("GET", key_path(bucket, "big.bin"), stream=True)
    assert get.status_code == 200
    assert hashlib.sha256(b"".join(get.iter_content(65536))).digest() == hashlib.sha256(body).digest()


def test_multipart_upload_through_proxy(bucket, s3_client):
    path = key_path(bucket, "multi part.bin")
    create = proxied("POST", path, query="uploads=")
    assert create.status_code == 200, create.text
    upload_id = create.text.split("<UploadId>")[1].split("</UploadId>")[0]
    parts = [os.urandom(5 * 1024 * 1024), os.urandom(1024)]
    etags = []
    for n, part in enumerate(parts, start=1):
        resp = proxied("PUT", path, body=part, query=f"partNumber={n}&uploadId={quote(upload_id, safe='')}")
        assert resp.status_code == 200, resp.text
        etags.append(resp.headers["ETag"])
    xml = "<CompleteMultipartUpload>" + "".join(
        f"<Part><PartNumber>{n}</PartNumber><ETag>{e}</ETag></Part>" for n, e in enumerate(etags, start=1)
    ) + "</CompleteMultipartUpload>"
    done = proxied("POST", path, body=xml.encode(), query=f"uploadId={quote(upload_id, safe='')}")
    assert done.status_code == 200, done.text
    head = s3_client.head_object(Bucket=bucket, Key="multi part.bin")
    assert head["ContentLength"] == sum(len(p) for p in parts)


def test_presigned_link_through_proxy(bucket):
    assert proxied("PUT", key_path(bucket, "shared file.txt"), body=b"shared").status_code == 200
    # What the console does: sign for the upstream, then swap in its origin.
    body = json.dumps({"bucket": bucket, "key": "shared file.txt", "expires": 300, "endpoint": SIGN}).encode()
    resp = proxied("POST", "/admin/presign", body=body, headers={"Content-Type": "application/json"})
    assert resp.status_code == 200, resp.text
    url = resp.json()["url"]
    assert url.startswith(SIGN + "/"), url
    link = PROXY + PREFIX + url[len(SIGN):]
    get = requests.get(link, verify=CA_BUNDLE, timeout=10)
    assert get.status_code == 200, get.text
    assert get.content == b"shared"


def test_objects_never_run_as_the_console_origin(bucket):
    # An object is served from the console's origin, where the session keys
    # live: opened as a document (a share link to an HTML file) it must get
    # an opaque origin and no scripts. Checked on a signed read and on a
    # presigned link, the way a victim would open it.
    html = b"<html><script>alert(sessionStorage.length)</script></html>"
    put = proxied("PUT", key_path(bucket, "evil.html"), body=html, headers={"Content-Type": "text/html"})
    assert put.status_code == 200, put.text
    body = json.dumps({"bucket": bucket, "key": "evil.html", "expires": 300, "endpoint": SIGN}).encode()
    url = proxied("POST", "/admin/presign", body=body, headers={"Content-Type": "application/json"}).json()["url"]
    for resp in (
        proxied("GET", key_path(bucket, "evil.html")),
        requests.get(PROXY + PREFIX + url[len(SIGN):], verify=CA_BUNDLE, timeout=10),
    ):
        assert resp.status_code == 200, resp.text
        assert resp.content == html
        assert resp.headers.get("Content-Security-Policy") == "sandbox; default-src 'none'"
        assert resp.headers.get("X-Content-Type-Options") == "nosniff"


def test_console_page_carries_csp_and_upstream():
    resp = requests.get(PROXY + "/", verify=CA_BUNDLE, timeout=10)
    assert resp.status_code == 200
    assert resp.headers.get("Content-Security-Policy") == "connect-src 'self'"
    assert f'upstream: "{SIGN}"' in resp.text


def test_client_ip_is_overwritten_not_appended():
    # A forged X-Forwarded-For must not reach Arca: nginx replaces it with the
    # peer address, so Arca's audit log and per-IP limiter see the real one.
    # The header is added after signing: nginx rewrites it, so a signed
    # X-Forwarded-For would no longer match. The unique User-Agent (never
    # signed) finds this request in the audit log, which is written
    # asynchronously.
    forged = "203.0.113.77"
    agent = "console-proxy-test-" + uuid.uuid4().hex
    resp = proxied("GET", "/admin/me", unsigned_headers={"X-Forwarded-For": forged, "User-Agent": agent})
    assert resp.status_code == 200, resp.text
    entry = None
    deadline = time.monotonic() + 10
    while entry is None and time.monotonic() < deadline:
        audit = proxied("GET", "/admin/audit", query="limit=50")
        assert audit.status_code == 200, audit.text
        entry = next((e for e in audit.json()["entries"] if e.get("user_agent") == agent), None)
        if entry is None:
            time.sleep(0.2)
    assert entry is not None, "request not found in the audit log"
    assert entry["source_ip"] and forged not in entry["source_ip"]

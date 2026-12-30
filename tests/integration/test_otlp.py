"""OpenTelemetry export, against a real Collector (`bin/test otlp`).

The Collector writes everything it receives to ARCA_OTLP_RECEIVED, one JSON
document per line. A request is followed from its x-amz-request-id, through the
trace id of its audit entry, to the spans and the log records received.
"""

import json
import os
import time
import uuid

import boto3
import pytest
import requests
from botocore.config import Config
from botocore.credentials import Credentials
from botocore.exceptions import ClientError

from test_monitoring import signed_request

RECEIVED = os.environ.get("ARCA_OTLP_RECEIVED")
pytestmark = pytest.mark.skipif(not RECEIVED, reason="needs the stack of `bin/test otlp`")

# service -> (service.name, OTLP header value the Collector must have received)
SERVERS = {
    "arca": ("arca", None),
    "arca-grpc-tls": ("arca-grpc-tls", "secret-of-arca-grpc-tls"),
    "arca-http": ("arca-http", "secret-of-arca-http"),
    "arca-http-tls": ("arca-http-tls", "secret-of-arca-http-tls"),
}
NODES = ["arca-1", "arca-2", "arca-3"]
KEY, SECRET = os.environ.get("AWS_ACCESS_KEY_ID"), os.environ.get("AWS_SECRET_ACCESS_KEY")


def s3(server):
    return boto3.client(
        "s3",
        endpoint_url=f"http://{server}:9000",
        aws_access_key_id=KEY,
        aws_secret_access_key=SECRET,
        region_name="us-east-1",
        config=Config(retries={"max_attempts": 0}, connect_timeout=5, read_timeout=10),
    )


def wait_for(what, probe, seconds=45):
    """The first truthy result of `probe`, polled until the deadline."""
    deadline = time.monotonic() + seconds
    while True:
        result = probe()
        if result:
            return result
        assert time.monotonic() < deadline, f"not seen within {seconds}s: {what}"
        time.sleep(0.5)


def new_bucket(server):
    """A bucket on a server that may still be starting (or without quorum)."""
    name = f"otlp-{uuid.uuid4().hex[:12]}"

    def create():
        try:
            s3(server).create_bucket(Bucket=name)
            return True
        except Exception:  # noqa: BLE001 - any failure means "not ready yet"
            return False

    wait_for(f"{server} ready", create, 60)
    return name


def attributes(item):
    """OTLP JSON attributes as a plain dict."""
    return {a["key"]: next(iter(a["value"].values()), None) for a in item.get("attributes", [])}


def received(signal, scope, items):
    """(resource attributes, item) for every span, metric or log record."""
    with open(RECEIVED, encoding="utf-8") as lines:
        for line in lines:
            if not line.endswith("\n"):
                return  # still being written
            for resource in json.loads(line).get(signal, []):
                attrs = attributes(resource["resource"])
                for group in resource[scope]:
                    for item in group.get(items, []):
                        yield attrs, item


def spans(trace_id):
    return [(r, s) for r, s in received("resourceSpans", "scopeSpans", "spans") if s["traceId"] == trace_id]


def log_records(trace_id):
    return [
        (r, rec)
        for r, rec in received("resourceLogs", "scopeLogs", "logRecords")
        if rec.get("traceId") == trace_id
    ]


def trace_id_of(server, response):
    """The trace id in the audit entry of a response's request."""
    request_id = response["ResponseMetadata"]["HTTPHeaders"]["x-amz-request-id"]

    def find():
        page = signed_request(
            "GET", f"http://{server}:9000/admin/audit?limit=1000", Credentials(KEY, SECRET)
        ).json()
        return next((e.get("trace_id") for e in page["entries"] if e["request_id"] == request_id), None)

    return wait_for(f"audit entry of {request_id} with a trace id", find)


@pytest.mark.otlp_signals
@pytest.mark.parametrize("server", SERVERS)
class TestEveryTransport:
    def test_a_request_is_followed_across_audit_trace_and_logs(self, server):
        service, header = SERVERS[server]
        bucket = new_bucket(server)
        trace_id = trace_id_of(server, s3(server).put_object(Bucket=bucket, Key="private-key", Body=b"x"))

        def complete():
            found = spans(trace_id)
            return found if any(not s.get("parentSpanId") for _, s in found) else None

        found = wait_for("the root span", complete)
        roots = [s for _, s in found if not s.get("parentSpanId")]
        assert [s["name"] for s in roots] == ["PutObject"]
        assert attributes(roots[0])["arca.bucket"] == bucket
        assert len(found) > 1, "no store call in the trace"
        for resource, _ in found:
            assert resource["service.name"] == service
            assert resource.get("test.header") == header
        assert "private-key" not in json.dumps([s for _, s in found]), "object key exported"

        ids = {s["spanId"] for _, s in found}
        records = wait_for("a log record of the same trace", lambda: log_records(trace_id))
        assert {r["service.name"] for r, _ in records} == {service}
        assert {rec["spanId"] for _, rec in records} <= ids
        assert {r.get("test.header") for r, _ in records} == {header}

    def test_metrics_match_the_prometheus_endpoint(self, server):
        service, header = SERVERS[server]
        bucket = new_bucket(server)
        for n in range(3):
            s3(server).put_object(Bucket=bucket, Key=f"k{n}", Body=b"x")
        text = requests.get(f"http://{server}:9000/admin/metrics", timeout=10).text
        prometheus = sum(
            float(line.rsplit(" ", 1)[1])
            for line in text.splitlines()
            if line.startswith("arca_requests_total{") and 'operation="PutObject"' in line
        )
        assert prometheus >= 3

        def exported():
            # Cumulative: the last value of each series is the current one.
            series = {}
            for resource, metric in received("resourceMetrics", "scopeMetrics", "metrics"):
                if metric["name"] != "arca_requests_total" or resource["service.name"] != service:
                    continue
                # Set in a cluster only: the nodes share the service name of `arca`.
                key = resource.get("service.instance.id")
                for point in metric["sum"]["dataPoints"]:
                    attrs = attributes(point)
                    if attrs["operation"] == "PutObject":
                        assert resource.get("test.header") == header
                        value = float(point.get("asInt", point.get("asDouble", 0)))
                        series[(key, tuple(sorted(attrs.items())))] = value
            totals = {}
            for (instance, _), value in series.items():
                totals[instance] = totals.get(instance, 0) + value
            return prometheus in totals.values()

        wait_for(f"arca_requests_total = {prometheus} for PutObject", exported)

    def test_the_client_cannot_choose_what_is_recorded(self, server):
        """Unsigned calls with a traceparent do not create cluster spans."""
        trace_id = uuid.uuid4().hex
        resp = requests.get(
            f"http://{server}:9000/cluster/v1/made-up-name",
            headers={"traceparent": f"00-{trace_id}-b7ad6b7169203331-01"},
            timeout=10,
        )
        assert resp.status_code in (403, 404)
        # A later request arriving proves the export had time to happen.
        bucket = new_bucket(server)
        later = trace_id_of(server, s3(server).put_object(Bucket=bucket, Key="k", Body=b"x"))
        wait_for("the later trace", lambda: spans(later))
        assert spans(trace_id) == []


@pytest.mark.otlp_signals
def test_a_cluster_write_is_one_trace_across_the_nodes():
    bucket = new_bucket("arca-1")

    def three_nodes():
        trace_id = trace_id_of("arca-1", s3("arca-1").put_object(Bucket=bucket, Key="k", Body=b"x"))
        time.sleep(6)  # the exporters' batch interval
        found = spans(trace_id)
        return found if len({r["service.instance.id"] for r, _ in found}) == 3 else None

    # Retried: right after the start a node may still be joining.
    found = wait_for("a trace with spans of all 3 nodes", three_nodes, 60)
    ids = {s["spanId"] for _, s in found}
    assert len([s for _, s in found if s.get("parentSpanId", "") not in ids]) == 1, "broken trace"


@pytest.mark.otlp_signals
def test_jaeger_shows_the_trace():
    """The link the console builds from trace_url_template leads to a trace."""
    bucket = new_bucket("arca")
    trace_id = trace_id_of("arca", s3("arca").put_object(Bucket=bucket, Key="k", Body=b"x"))

    def in_jaeger():
        resp = requests.get(f"http://jaeger:16686/api/traces/{trace_id}", timeout=10)
        return resp.ok and resp.json().get("data")

    traces = wait_for("the trace in Jaeger", in_jaeger)
    assert "PutObject" in {s["operationName"] for s in traces[0]["spans"]}


def serve_for(seconds):
    """Writes and reads on every server; the slowest request of each."""
    buckets = {server: new_bucket(server) for server in SERVERS}
    slowest = dict.fromkeys(SERVERS, 0.0)
    requests_done = 0
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        for server, bucket in buckets.items():
            started = time.monotonic()
            s3_client = CLIENTS.setdefault(server, s3(server))
            s3_client.put_object(Bucket=bucket, Key="k", Body=b"payload")
            assert s3_client.get_object(Bucket=bucket, Key="k")["Body"].read() == b"payload"
            slowest[server] = max(slowest[server], time.monotonic() - started)
            requests_done += 2
    return requests_done, slowest


CLIENTS = {}


@pytest.mark.otlp_outage
def test_requests_are_served_while_the_collector_stops_and_restarts():
    """Any failed request raises: the client does not retry."""
    count, slowest = serve_for(25)
    print(f"{count} requests, slowest PUT+GET: {slowest}")
    assert count > 100
    assert max(slowest.values()) < 3, slowest


@pytest.mark.otlp_collector_down
def test_requests_are_served_with_the_collector_down():
    _, slowest = serve_for(3)
    assert max(slowest.values()) < 3, slowest
    with pytest.raises(ClientError):
        s3("arca").get_object(Bucket="no-such-bucket-otlp", Key="k")

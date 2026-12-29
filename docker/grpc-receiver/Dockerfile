# Stage 1: generate the protobuf/gRPC stubs. grpcio-tools is build-time only
# (~50 MB of protoc machinery) and has no business in the runtime image.
FROM python:alpine AS stubs

WORKDIR /stubs
COPY arca_notifications.proto requirements.txt ./
# grpcio-tools at the runtime's grpcio version (read from requirements.txt):
# the generated *_pb2_grpc.py refuses to load under an older grpcio, so a
# floating grpcio-tools breaks the receiver the day a newer one is released.
RUN pip install --no-cache-dir --only-binary=:all: \
        "grpcio-tools==$(sed -n 's/^grpcio==//p' requirements.txt)" && \
    python -m grpc_tools.protoc -I. --python_out=. --grpc_python_out=. \
        arca_notifications.proto

# Stage 2: runtime. `--only-binary=:all:` fails the build loudly if a musl
# wheel is ever missing, instead of silently falling back to compiling grpcio
# from source — which is what used to pull gcc/g++/musl-dev in and inflate
# this image to 820 MB. pip itself is removed once the requirements are
# installed: nothing needs it at runtime, and its vendored copies of
# msgpack/setuptools are perpetually behind their own advisories.
FROM python:alpine

# Point upgrades only, never a blanket `apk upgrade` (irreproducible builds).
# `>=` rather than `=` because Alpine drops superseded versions from the repo
# index, turning an exact pin into a build failure later on.
# busybox, busybox-binsh, ssl_client >= 1.38.0-r13 -- BusyBox CVE-2026-124747,
#   -38753, -38755, CVE-2025-60876 (the base image ships 1.38.0-r9).
# sqlite-libs >= 3.54.1-r1 -- SQLite CVE-2026-119586 (the base image ships
#   3.54.1-r0).
RUN apk add --no-cache 'busybox>=1.38.0-r13' 'busybox-binsh>=1.38.0-r13' \
        'ssl_client>=1.38.0-r13' 'sqlite-libs>=3.54.1-r1'

WORKDIR /app

COPY requirements.txt ./
RUN pip install --no-cache-dir --only-binary=:all: -r requirements.txt && \
    rm -rf /usr/local/lib/python*/site-packages/pip \
           /usr/local/lib/python*/site-packages/pip-*.dist-info \
           /usr/local/lib/python*/ensurepip /usr/local/bin/pip*

COPY --from=stubs /stubs/arca_notifications_pb2.py \
                  /stubs/arca_notifications_pb2_grpc.py ./
COPY server.py ./

RUN adduser --disabled-password --no-create-home --gecos '' receiver && \
    chown -R receiver:receiver /app

EXPOSE 50051 8080

HEALTHCHECK --interval=2s --timeout=5s --start-period=5s --retries=15 \
    CMD python -c "import urllib.request; urllib.request.urlopen('http://localhost:8080/health', timeout=3)" || exit 1

USER receiver

CMD ["python", "-u", "server.py"]

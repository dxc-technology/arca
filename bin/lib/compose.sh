# Shared library for Arca bin/ scripts.
# Provides plugin-based Docker Compose and TOML config composition.
#
# Source this file from bin/ scripts:
#   source "$(dirname "$0")/lib/compose.sh"
#
# Usage:
#   enable_tls_auto         # register TLS, serving the user's certs/ or local ones
#   use_release <tag>       # run the published images (latest, X, X.Y, X.Y.Z), no build
#   prepare_local_certs     # keep the local certificates valid (after the build)
#   enable_encryption       # register local-key encryption (global)
#   enable_encryption_per_bucket  # register local-key encryption (per-bucket)
#   enable_kms              # register KMS encryption (global)
#   enable_kms_per_bucket   # register KMS encryption (per-bucket)
#   use_test_project <name> # isolate a self-contained test suite (call first)
#   build_config            # concatenate fragments into .generated.toml
#   COMPOSE="$(compose_cmd)" # build docker compose command
#   save_env                # persist feature state for other scripts
#   load_env                # restore feature state from .arca-env

REPO_ROOT="$(git rev-parse --show-toplevel)"
GENERATED_CONFIG="$REPO_ROOT/config/.generated.toml"
ENV_FILE="$REPO_ROOT/.arca-env"
FRAGMENTS_DIR="$REPO_ROOT/config/fragments"
CERTS_DIR="$REPO_ROOT/certs"
DOCKER_ENV_FILE="$REPO_ROOT/docker/.env"

# SANs of the generated local certificate; ARCA_TLS_SANS (environment or
# docker/.env) appends to them.
LOCAL_TLS_SANS="localhost,127.0.0.1,::1,arca"

# shellcheck source=bin/lib/images.sh
source "$(dirname "${BASH_SOURCE[0]}")/images.sh"

# Compose project; empty is compose's default, the developer's stack.
_COMPOSE_PROJECT=""

# Feature tracking
_FEATURES=()
_HAS_TLS=false
_HAS_ENCRYPTION=false
_HAS_KMS=false
_HAS_POSTGRES=false
_HAS_NOTIFICATIONS=false
_HAS_CONNECTOR_REDIS=false
_HAS_CONNECTOR_NATS=false
_HAS_CONNECTOR_MQTT=false
_HAS_CONNECTOR_POSTGRESQL=false
_HAS_CONNECTOR_MYSQL=false
_HAS_CONNECTOR_MONGODB=false
_HAS_CONNECTOR_KAFKA=false
_HAS_CONNECTOR_AMQP=false
_HAS_CONNECTOR_ELASTICSEARCH=false
_HAS_CONNECTOR_SYSLOG=false
_HAS_CONNECTOR_SMTP=false
_HAS_CONNECTOR_GRPC=false
_HAS_REPLICATION=false
_HAS_CLUSTER=false
_HAS_OTLP=false

# --- Feature registration ---

enable_tls() {
    if $_HAS_TLS; then return; fi
    _HAS_TLS=true
    _FEATURES+=(tls)
}

enable_tls_explicit() {
    # For tests: use explicit cert filenames instead of auto-detect.
    # Replaces the tls fragment, so enable_tls must NOT also be called.
    if $_HAS_TLS; then
        echo "Error: cannot combine --tls with tls-explicit (both define [server.tls])" >&2
        exit 1
    fi
    _HAS_TLS=true
    _FEATURES+=(tls-explicit)
}

# ARCA_RELEASE is only ever set by use_release / load_env: a value left in
# the caller's shell must not turn a local build into a "release" tag (the
# self-contained test suites and bin/screenshots build and run locally).
# Exported empty rather than unset: compose reads docker/.env too, and only
# an exported value (even an empty one) takes precedence over it.
export ARCA_RELEASE=

# --- Published images ---
#
# By default compose runs the images built from this working tree. With
# `--release <tag>` it runs the published ones instead (ARCA_RELEASE, which
# the `image:` lines of docker/docker-compose*.yml read): they are public on
# ghcr.io, so there is nothing to build and no login. The choice is saved in
# .arca-env like the features, so bin/console and `bin/arca stop` follow it.

use_release() {     # use_release <tag>
    if ! valid_image_tag "$1"; then
        echo "Error: '$1' is not a published image tag (latest, X, X.Y or X.Y.Z)" >&2
        return 1
    fi
    if [[ "${BUILD_TARGET:-}" == "development" ]]; then
        echo "Error: --release and --dev are mutually exclusive: only the production images are published" >&2
        return 1
    fi
    export ARCA_RELEASE="$1"
}

# --- TLS certificates ---
#
# `--tls` serves the user's own certificates when certs/ holds any, and
# otherwise a local CA + server certificate in certs/local, which
# `arca tls ensure` creates and keeps valid (the CA key sits in
# certs/local-ca, never mounted in a container). The choice is made again on
# every start, so dropping real certificates in certs/ wins at the next start
# and removing them falls back to the local ones. Nothing in certs/ itself is
# ever written.

# Any certificate or key file directly in certs/ (symlinks followed; the
# local*/ subdirectories are Arca's own).
has_user_certs() {
    [[ -n "$(find -L "$CERTS_DIR" -maxdepth 1 -type f \
        \( -name '*.pem' -o -name '*.crt' -o -name '*.cert' -o -name '*.key' \) \
        2>/dev/null | head -n 1)" ]]
}

enable_tls_auto() {
    if has_user_certs; then
        enable_tls                          # auto-detect, as with any cert_dir
        export ARCA_CERTS_DIR=../certs
    else
        enable_tls_explicit                 # known names: the dir also holds the CA cert
        export ARCA_CERTS_DIR=../certs/local
    fi
}

# A value from the environment, else from docker/.env (quotes stripped).
dotenv_value() {
    local name="$1" value
    if [[ -n "${!name:-}" ]]; then
        echo "${!name}"
        return
    fi
    [[ -f "$DOCKER_ENV_FILE" ]] || return 0
    value="$(sed -n "s/^[[:space:]]*$name=//p" "$DOCKER_ENV_FILE" | tail -n 1)"
    value="${value%\"}"; value="${value#\"}"
    value="${value%\'}"; value="${value#\'}"
    echo "$value"
}

# The development image is selected by BUILD_TARGET, which compose also reads
# from docker/.env: take it from there when the shell has none, so the image
# the scripts look for is the one compose runs.
adopt_dotenv_build_target() {
    local target
    [[ -z "${BUILD_TARGET:-}" ]] || return 0
    target="$(dotenv_value BUILD_TARGET)"
    [[ -z "$target" ]] || export BUILD_TARGET="$target"
}

# Prints --build when this tree's own image is missing. Suites that must test
# the working tree (bin/s3-tests) use it: a plain `bin/arca start` would pull
# the published latest instead, which is not the code under test.
build_flag_if_missing() {
    adopt_dotenv_build_target
    docker image inspect "$(image_ref arca)" >/dev/null 2>&1 || echo --build
}

# Keep certs/local valid with `arca tls ensure`; a no-op when serving the
# user's certificates. Needs the arca image, so call it after the build. Runs
# as the host user with Arca's service group: the host user owns the files,
# Arca (65532) and the console (group_add 65532) read the 0640 key.
prepare_local_certs() {
    [[ "${ARCA_CERTS_DIR:-}" == "../certs/local" ]] || return 0
    local image sans extra
    image="$(image_ref arca)"
    if ! docker image inspect "$image" >/dev/null 2>&1; then
        if [[ -n "${ARCA_RELEASE:-}" ]]; then
            $(compose_cmd) pull arca || return 1
        else
            $(compose_cmd) build arca || return 1
        fi
    fi
    sans="$LOCAL_TLS_SANS"
    extra="$(dotenv_value ARCA_TLS_SANS)"
    [[ -n "$extra" ]] && sans="$sans,$extra"
    mkdir -p "$CERTS_DIR/local" "$CERTS_DIR/local-ca"
    # Mounted at its relative path in the repository, so the paths the command
    # prints (e.g. the CA certificate to trust) are the ones on the host.
    docker run --rm --user "$(id -u):65532" -v "$CERTS_DIR:/repo/certs" -w /repo "$image" \
        tls ensure --output-dir certs/local --ca-dir certs/local-ca --sans "$sans"
}

# The name `bin/test integration` reaches a server with the user's own
# certificates under, from its DNS SANs (stdin, one per line):
# ARCA_TLS_HOSTNAME (environment or docker/.env) if set, else the first plain
# name, else the first wildcard made concrete (`*.example.org` covers any
# single label, so `arca.example.org` is valid for it).
pick_tls_hostname() {
    local override sans plain wildcard
    override="$(dotenv_value ARCA_TLS_HOSTNAME)"
    if [[ -n "$override" ]]; then
        echo "$override"
        return 0
    fi
    sans="$(cat)"
    plain="$(grep -v '^\*\.' <<< "$sans" | grep -m1 . || true)"
    if [[ -n "$plain" ]]; then
        echo "$plain"
        return 0
    fi
    wildcard="$(grep -m1 '^\*\.' <<< "$sans" || true)"
    if [[ -n "$wildcard" ]]; then
        echo "arca.${wildcard#\*.}"
        return 0
    fi
    return 1
}

# For a client container reaching the running server over TLS with the user's
# own certificates: picks the DNS name to reach it under (from the served
# certificate, see pick_tls_hostname) and writes a compose override resolving
# that name to the arca container in <service>. Sets TLS_CLIENT_HOSTNAME and
# TLS_CLIENT_OVERRIDE (the caller removes the file); both stay empty for plain
# HTTP and for certs/local, whose certificate covers the name `arca`.
resolve_tls_client_name() {  # resolve_tls_client_name <compose command> <service>
    local compose="$1" service="$2" server ip
    TLS_CLIENT_HOSTNAME=""
    TLS_CLIENT_OVERRIDE=""
    $_HAS_TLS && [[ "${ARCA_CERTS_DIR:-../certs}" != "../certs/local" ]] || return 0
    if ! TLS_CLIENT_HOSTNAME="$($compose run --rm --no-deps -T --entrypoint python test \
            tools/served_tls_sans.py arca 9000 | pick_tls_hostname)"; then
        echo "Error: the served certificate has no DNS name to reach it under." >&2
        echo "Set ARCA_TLS_HOSTNAME in docker/.env to a name it covers." >&2
        return 1
    fi
    server="$($compose ps -q arca 2>/dev/null)"
    ip="$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$server")"
    TLS_CLIENT_OVERRIDE="$(extra_hosts_override "$service" "$TLS_CLIENT_HOSTNAME" "$ip")" || return 1
}

# `compose run` options pointing the integration suite at the running server,
# one per line: nothing for plain HTTP (the compose default); the local CA as
# the trust anchor for certs/local; for the user's certificates, the name they
# were issued for (argument), verified against the system CAs.
integration_endpoint_args() {  # integration_endpoint_args <tls hostname>
    $_HAS_TLS || return 0
    if [[ "${ARCA_CERTS_DIR:-../certs}" == "../certs/local" ]]; then
        printf '%s\n' -e ARCA_ENDPOINT=https://arca:9000 \
            -e AWS_CA_BUNDLE=/etc/arca/certs/arca-ca.crt
    else
        printf '%s\n' -e "ARCA_ENDPOINT=https://$1:9000"
    fi
}

# `compose run` options enabling the integration suites that only make sense
# on a server with a given feature, one per line, from the registered
# features (load_env restores the running server's). The suites skip without
# them:
#   test_encryption.py             ARCA_ENCRYPTION_ENABLED  global encryption on
#   test_per_bucket_encryption.py  ARCA_PER_BUCKET_ENCRYPTION  a master key, global off
#   test_recrypt.py                  (same)
#   test_kms.py                    ARCA_KMS_ENABLED  global encryption, key from OpenBAO
# The master key's source (config or KMS) does not change the S3 behaviour, so
# a KMS server runs the generic suites too; test_kms.py itself asserts global
# encryption, so a per-bucket KMS server does not run it.
integration_feature_env() {
    local feat
    for feat in "${_FEATURES[@]}"; do
        case "$feat" in
            encryption)
                printf '%s\n' -e ARCA_ENCRYPTION_ENABLED=1 ;;
            kms)
                printf '%s\n' -e ARCA_ENCRYPTION_ENABLED=1 -e ARCA_KMS_ENABLED=1 ;;
            encryption-per-bucket|kms-per-bucket)
                printf '%s\n' -e ARCA_PER_BUCKET_ENCRYPTION=1 ;;
        esac
    done
}

# A compose override (outside the repository) resolving <host> to <ip> in one
# service; prints its path. The caller removes it.
extra_hosts_override() {  # extra_hosts_override <service> <host> <ip>
    local file
    file="$(mktemp "${TMPDIR:-/tmp}/arca-extra-hosts.XXXXXX")" || return 1
    printf 'services:\n  %s:\n    extra_hosts:\n      - "%s:%s"\n' "$1" "$2" "$3" > "$file"
    echo "$file"
}

# Self-contained TLS suites (bin/test tls, bin/perf-test --tls) get their own
# throwaway CA + server certificate in a named volume, never in certs/: a
# bind mount would both risk the user's files and fail on Linux, where the
# 65532 container user cannot write the host user's directory (the former
# TD-026).
# Clients verify against the volume's arca-ca.crt: TLS verification stays on.
TEST_CERTS_VOLUME="arca-tls-test-certs"

make_test_certs() {     # make_test_certs <sans>
    local image
    image="$(image_repo arca):${BUILD_TARGET:-production}"
    docker volume rm -f "$TEST_CERTS_VOLUME" >/dev/null || return 1
    docker volume create "$TEST_CERTS_VOLUME" >/dev/null || return 1
    # A fresh volume is root-owned; `arca tls generate` runs as 65532.
    docker run --rm -v "$TEST_CERTS_VOLUME:/certs" alpine chown 65532:65532 /certs || return 1
    docker run --rm -v "$TEST_CERTS_VOLUME:/certs" "$image" \
        tls generate --output-dir /certs --sans "$1" >/dev/null || return 1
    export ARCA_CERTS_DIR="$TEST_CERTS_VOLUME"
}

remove_test_certs() {
    docker volume rm -f "$TEST_CERTS_VOLUME" >/dev/null 2>&1 || true
}

_check_encryption_conflict() {
    if $_HAS_ENCRYPTION || $_HAS_KMS; then
        echo "Error: --encryption and --kms are mutually exclusive" >&2
        exit 1
    fi
}

enable_encryption() {
    _check_encryption_conflict
    _HAS_ENCRYPTION=true
    _FEATURES+=(encryption)
}

enable_encryption_per_bucket() {
    _check_encryption_conflict
    _HAS_ENCRYPTION=true
    _FEATURES+=(encryption-per-bucket)
}

enable_kms() {
    _check_encryption_conflict
    _HAS_KMS=true
    _FEATURES+=(kms)
}

enable_kms_per_bucket() {
    _check_encryption_conflict
    _HAS_KMS=true
    _FEATURES+=(kms-per-bucket)
}

enable_postgres() {
    if $_HAS_POSTGRES; then return; fi
    _HAS_POSTGRES=true
    _FEATURES+=(postgres)
}

enable_notifications() {
    if $_HAS_NOTIFICATIONS; then return; fi
    _HAS_NOTIFICATIONS=true
    _FEATURES+=(notifications)
}

enable_connector_redis() {
    if $_HAS_CONNECTOR_REDIS; then return; fi
    _HAS_CONNECTOR_REDIS=true
    enable_notifications
    _FEATURES+=(connector-redis)
}

enable_connector_nats() {
    if $_HAS_CONNECTOR_NATS; then return; fi
    _HAS_CONNECTOR_NATS=true
    enable_notifications
    _FEATURES+=(connector-nats)
}

enable_connector_mqtt() {
    if $_HAS_CONNECTOR_MQTT; then return; fi
    _HAS_CONNECTOR_MQTT=true
    enable_notifications
    _FEATURES+=(connector-mqtt)
}

enable_connector_postgresql() {
    if $_HAS_CONNECTOR_POSTGRESQL; then return; fi
    _HAS_CONNECTOR_POSTGRESQL=true
    enable_notifications
    _FEATURES+=(connector-postgresql)
}

enable_connector_mysql() {
    if $_HAS_CONNECTOR_MYSQL; then return; fi
    _HAS_CONNECTOR_MYSQL=true
    enable_notifications
    _FEATURES+=(connector-mysql)
}

enable_connector_mongodb() {
    if $_HAS_CONNECTOR_MONGODB; then return; fi
    _HAS_CONNECTOR_MONGODB=true
    enable_notifications
    _FEATURES+=(connector-mongodb)
}

enable_connector_kafka() {
    if $_HAS_CONNECTOR_KAFKA; then return; fi
    _HAS_CONNECTOR_KAFKA=true
    enable_notifications
    _FEATURES+=(connector-kafka)
}

enable_connector_amqp() {
    if $_HAS_CONNECTOR_AMQP; then return; fi
    _HAS_CONNECTOR_AMQP=true
    enable_notifications
    _FEATURES+=(connector-amqp)
}

enable_connector_elasticsearch() {
    if $_HAS_CONNECTOR_ELASTICSEARCH; then return; fi
    _HAS_CONNECTOR_ELASTICSEARCH=true
    enable_notifications
    _FEATURES+=(connector-elasticsearch)
}

enable_connector_syslog() {
    if $_HAS_CONNECTOR_SYSLOG; then return; fi
    _HAS_CONNECTOR_SYSLOG=true
    enable_notifications
    _FEATURES+=(connector-syslog)
}

enable_connector_smtp() {
    if $_HAS_CONNECTOR_SMTP; then return; fi
    _HAS_CONNECTOR_SMTP=true
    enable_notifications
    _FEATURES+=(connector-smtp)
}

enable_connector_grpc() {
    if $_HAS_CONNECTOR_GRPC; then return; fi
    _HAS_CONNECTOR_GRPC=true
    enable_notifications
    _FEATURES+=(connector-grpc)
}

enable_replication() {
    if $_HAS_REPLICATION; then return; fi
    _HAS_REPLICATION=true
    _FEATURES+=(replication)
}

enable_cluster() {
    if $_HAS_CLUSTER; then return; fi
    _HAS_CLUSTER=true
    _FEATURES+=(cluster)
}

enable_otlp() {
    if $_HAS_OTLP; then return; fi
    _HAS_OTLP=true
    _FEATURES+=(otlp)
}

# --- Test isolation ---
#
# A self-contained test suite starts, recreates and finally `down -v`s its own
# Arca. In the developer's compose project that is the developer's server, its
# data volume and its generated config. use_test_project moves the suite to a
# project of its own (containers, networks and volumes are project-scoped),
# with its own generated config, and moves every host port its services
# publish to an ephemeral loopback one: the suites reach their services over
# the compose network, and a fixed port would collide with the developer's
# running server. .arca-env is only ever written by bin/arca.
#
# Its servers get the fixed root credential below, the default of the suites:
# they are reachable from this machine only and live as long as the run.
TEST_ACCESS_KEY="AKIA5B6BSHJA8CIHZSVG"
TEST_SECRET_KEY="hQBDe6WnX9umjbSGCrld7YRUoYfaQUhUcJS/UAgv"

use_test_credentials() {
    export ARCA_ROOT_ACCESS_KEY="$TEST_ACCESS_KEY" ARCA_ROOT_SECRET_KEY="$TEST_SECRET_KEY"
}

use_test_project() {    # use_test_project <name>
    _COMPOSE_PROJECT="arca-test-$1"
    GENERATED_CONFIG="$REPO_ROOT/config/.generated-test-$1.toml"
    export ARCA_GENERATED_CONFIG="$GENERATED_CONFIG"
    local port
    for port in ARCA_HOST_PORT ARCA_REPLICA_HOST_PORT OPENBAO_HOST_PORT \
            POSTGRES_HOST_PORT WEBHOOK_RECEIVER_HOST_PORT \
            ARCA_NODE1_HOST_PORT ARCA_NODE2_HOST_PORT ARCA_NODE3_HOST_PORT \
            CONSOLE_HOST_PORT CONSOLE_TLS_HOST_PORT \
            JAEGER_HOST_PORT; do
        export "$port=0"
    done
    export ARCA_BIND_ADDRESS=127.0.0.1
    use_test_credentials
}

# --- Credentials for the running server ---
#
# The server `bin/arca start` started has a root credential only its owner
# knows. A script that needs to talk to it creates a root credential of its
# own and removes it when it ends; compose hands it to the test containers.
_TEMP_ACCESS_KEY=""
_TEMP_COMPOSE=""

create_temp_credential() {  # create_temp_credential <compose command> <script>
    local out
    out="$($1 exec -T arca /usr/local/bin/arca credential add \
        --description "temporary, $2" 2>&1)" || {
        echo "Error: cannot create a credential on the running server:" >&2
        echo "$out" >&2
        return 1
    }
    _TEMP_COMPOSE="$1"
    _TEMP_ACCESS_KEY="$(awk '/Access Key:/ {print $NF}' <<< "$out")"
    ARCA_ROOT_SECRET_KEY="$(awk '/Secret Key:/ {print $NF}' <<< "$out")"
    export ARCA_ROOT_ACCESS_KEY="$_TEMP_ACCESS_KEY" ARCA_ROOT_SECRET_KEY
    if [[ -z "$_TEMP_ACCESS_KEY" || -z "$ARCA_ROOT_SECRET_KEY" ]]; then
        echo "Error: unexpected output of arca credential add on the running server" >&2
        return 1
    fi
}

remove_temp_credential() {
    [[ -n "$_TEMP_ACCESS_KEY" ]] || return 0
    $_TEMP_COMPOSE exec -T arca /usr/local/bin/arca credential remove "$_TEMP_ACCESS_KEY" \
        >/dev/null 2>&1 ||
        echo "Warning: could not remove the temporary credential $_TEMP_ACCESS_KEY: remove it by hand" >&2
    _TEMP_ACCESS_KEY=""
}

# --- Config generation ---

build_config() {
    local fragments=("$FRAGMENTS_DIR/base.toml")

    for feat in "${_FEATURES[@]}"; do
        local frag="$FRAGMENTS_DIR/${feat}.toml"
        if [[ ! -f "$frag" ]]; then
            echo "Error: missing fragment: $frag" >&2
            exit 1
        fi
        fragments+=("$frag")
    done

    # Concatenate fragments with blank line separators
    {
        echo "# Auto-generated config -- do not edit."
        echo "# Features: ${_FEATURES[*]:-base}"
        echo "# Generated: $(date -u '+%Y-%m-%dT%H:%M:%SZ')"
        for frag in "${fragments[@]}"; do
            echo ""
            cat "$frag"
        done
    } > "$GENERATED_CONFIG"
}

# --- Compose command building ---

compose_cmd() {
    local files=("$REPO_ROOT/docker/docker-compose.yml")

    for feat in "${_FEATURES[@]}"; do
        case "$feat" in
            tls|tls-explicit)
                # TLS infrastructure: cert mounts, console HTTPS
                local tls_file="$REPO_ROOT/docker/docker-compose.tls.yml"
                # Avoid adding it twice (tls and tls-explicit both need it)
                local already=false
                for f in "${files[@]}"; do
                    [[ "$f" == "$tls_file" ]] && already=true
                done
                if ! $already; then
                    files+=("$tls_file")
                fi
                ;;
            kms|kms-per-bucket)
                # KMS infrastructure: openbao, openbao-init
                local kms_file="$REPO_ROOT/docker/docker-compose.kms.yml"
                local already=false
                for f in "${files[@]}"; do
                    [[ "$f" == "$kms_file" ]] && already=true
                done
                if ! $already; then
                    files+=("$kms_file")
                fi
                ;;
            postgres)
                # PostgreSQL metadata backend
                local pg_file="$REPO_ROOT/docker/docker-compose.postgres.yml"
                local already=false
                for f in "${files[@]}"; do
                    [[ "$f" == "$pg_file" ]] && already=true
                done
                if ! $already; then
                    files+=("$pg_file")
                fi
                ;;
            notifications)
                # Webhook receiver for notification tests
                local notif_file="$REPO_ROOT/docker/docker-compose.notifications.yml"
                local already=false
                for f in "${files[@]}"; do
                    [[ "$f" == "$notif_file" ]] && already=true
                done
                if ! $already; then
                    files+=("$notif_file")
                fi
                ;;
            connector-redis)
                # Redis receiver for connector tests
                local redis_file="$REPO_ROOT/docker/docker-compose.connector-redis.yml"
                local already=false
                for f in "${files[@]}"; do
                    [[ "$f" == "$redis_file" ]] && already=true
                done
                if ! $already; then
                    files+=("$redis_file")
                fi
                ;;
            connector-nats)
                # NATS receiver for connector tests
                local nats_file="$REPO_ROOT/docker/docker-compose.connector-nats.yml"
                local already=false
                for f in "${files[@]}"; do
                    [[ "$f" == "$nats_file" ]] && already=true
                done
                if ! $already; then
                    files+=("$nats_file")
                fi
                ;;
            connector-mqtt)
                # MQTT broker for connector tests
                local mqtt_file="$REPO_ROOT/docker/docker-compose.connector-mqtt.yml"
                local already=false
                for f in "${files[@]}"; do
                    [[ "$f" == "$mqtt_file" ]] && already=true
                done
                if ! $already; then
                    files+=("$mqtt_file")
                fi
                ;;
            connector-postgresql)
                # PostgreSQL receiver for connector tests
                local pg_file="$REPO_ROOT/docker/docker-compose.connector-postgresql.yml"
                local already=false
                for f in "${files[@]}"; do
                    [[ "$f" == "$pg_file" ]] && already=true
                done
                if ! $already; then
                    files+=("$pg_file")
                fi
                ;;
            connector-mysql)
                # MySQL receiver for connector tests
                local mysql_file="$REPO_ROOT/docker/docker-compose.connector-mysql.yml"
                local already=false
                for f in "${files[@]}"; do
                    [[ "$f" == "$mysql_file" ]] && already=true
                done
                if ! $already; then
                    files+=("$mysql_file")
                fi
                ;;
            connector-mongodb)
                # MongoDB receiver for connector tests
                local mongodb_file="$REPO_ROOT/docker/docker-compose.connector-mongodb.yml"
                local already=false
                for f in "${files[@]}"; do
                    [[ "$f" == "$mongodb_file" ]] && already=true
                done
                if ! $already; then
                    files+=("$mongodb_file")
                fi
                ;;
            connector-kafka)
                # Kafka broker for connector tests
                local kafka_file="$REPO_ROOT/docker/docker-compose.connector-kafka.yml"
                local already=false
                for f in "${files[@]}"; do
                    [[ "$f" == "$kafka_file" ]] && already=true
                done
                if ! $already; then
                    files+=("$kafka_file")
                fi
                ;;
            connector-amqp)
                # RabbitMQ broker for connector tests
                local amqp_file="$REPO_ROOT/docker/docker-compose.connector-amqp.yml"
                local already=false
                for f in "${files[@]}"; do
                    [[ "$f" == "$amqp_file" ]] && already=true
                done
                if ! $already; then
                    files+=("$amqp_file")
                fi
                ;;
            connector-elasticsearch)
                # Elasticsearch for connector tests
                local es_file="$REPO_ROOT/docker/docker-compose.connector-elasticsearch.yml"
                local already=false
                for f in "${files[@]}"; do
                    [[ "$f" == "$es_file" ]] && already=true
                done
                if ! $already; then
                    files+=("$es_file")
                fi
                ;;
            connector-syslog)
                # Syslog receiver for connector tests
                local syslog_file="$REPO_ROOT/docker/docker-compose.connector-syslog.yml"
                local already=false
                for f in "${files[@]}"; do
                    [[ "$f" == "$syslog_file" ]] && already=true
                done
                if ! $already; then
                    files+=("$syslog_file")
                fi
                ;;
            connector-smtp)
                # Mailpit SMTP receiver for connector tests
                local smtp_file="$REPO_ROOT/docker/docker-compose.connector-smtp.yml"
                local already=false
                for f in "${files[@]}"; do
                    [[ "$f" == "$smtp_file" ]] && already=true
                done
                if ! $already; then
                    files+=("$smtp_file")
                fi
                ;;
            connector-grpc)
                # Python gRPC receiver for connector tests
                local grpc_file="$REPO_ROOT/docker/docker-compose.connector-grpc.yml"
                local already=false
                for f in "${files[@]}"; do
                    [[ "$f" == "$grpc_file" ]] && already=true
                done
                if ! $already; then
                    files+=("$grpc_file")
                fi
                ;;
            replication)
                # Second Arca instance for replication testing
                local repl_file="$REPO_ROOT/docker/docker-compose.replication.yml"
                local already=false
                for f in "${files[@]}"; do
                    [[ "$f" == "$repl_file" ]] && already=true
                done
                if ! $already; then
                    files+=("$repl_file")
                fi
                ;;
            otlp)
                # OpenTelemetry Collector and Jaeger
                files+=("$REPO_ROOT/docker/docker-compose.otlp.yml")
                ;;
        esac
    done

    # If any features are active, mount the generated config
    if [[ ${#_FEATURES[@]} -gt 0 ]]; then
        files+=("$REPO_ROOT/docker/docker-compose.config.yml")
    fi

    local cmd="docker compose"
    if [[ -n "$_COMPOSE_PROJECT" ]]; then
        cmd="$cmd -p $_COMPOSE_PROJECT"
    fi
    for f in "${files[@]}"; do
        cmd="$cmd -f $f"
    done
    echo "$cmd"
}

# --- State persistence ---

save_env() {
    {
        echo "# Arca environment state -- auto-generated, do not edit."
        echo "FEATURES=\"${_FEATURES[*]}\""
        echo "BUILD_TARGET=\"${BUILD_TARGET:-production}\""
        echo "ARCA_CERTS_DIR=\"${ARCA_CERTS_DIR:-}\""
        echo "ARCA_RELEASE=\"${ARCA_RELEASE:-}\""
    } > "$ENV_FILE"
}

load_env() {
    if [[ ! -f "$ENV_FILE" ]]; then
        # No state file: use base compose (no features)
        return
    fi

    # Source the env file to get FEATURES and BUILD_TARGET
    local saved_features=""
    local saved_build_target=""
    local saved_certs_dir=""
    local saved_release=""
    while IFS='=' read -r key value; do
        # Skip comments and empty lines
        [[ "$key" =~ ^#.*$ || -z "$key" ]] && continue
        # Strip quotes from value
        value="${value%\"}"
        value="${value#\"}"
        case "$key" in
            FEATURES)      saved_features="$value" ;;
            BUILD_TARGET)  saved_build_target="$value" ;;
            ARCA_CERTS_DIR) saved_certs_dir="$value" ;;
            ARCA_RELEASE)  saved_release="$value" ;;
        esac
    done < "$ENV_FILE"

    # Restore BUILD_TARGET
    if [[ -n "$saved_build_target" ]]; then
        export BUILD_TARGET="$saved_build_target"
    fi

    # Restore the published release the stack runs, if it is not built locally
    if [[ -n "$saved_release" ]]; then
        export ARCA_RELEASE="$saved_release"
    fi

    # Restore the certificate directory chosen at start (see enable_tls_auto)
    if [[ -n "$saved_certs_dir" ]]; then
        export ARCA_CERTS_DIR="$saved_certs_dir"
    fi

    # Re-register features
    for feat in $saved_features; do
        case "$feat" in
            tls)                    enable_tls ;;
            tls-explicit)           enable_tls_explicit ;;
            encryption)             enable_encryption ;;
            encryption-per-bucket)  enable_encryption_per_bucket ;;
            kms)                    enable_kms ;;
            kms-per-bucket)         enable_kms_per_bucket ;;
            postgres)               enable_postgres ;;
            notifications)          enable_notifications ;;
            connector-redis)        enable_connector_redis ;;
            connector-nats)         enable_connector_nats ;;
            connector-mqtt)         enable_connector_mqtt ;;
            connector-postgresql)   enable_connector_postgresql ;;
            connector-mysql)        enable_connector_mysql ;;
            connector-mongodb)      enable_connector_mongodb ;;
            connector-kafka)        enable_connector_kafka ;;
            connector-amqp)         enable_connector_amqp ;;
            connector-elasticsearch) enable_connector_elasticsearch ;;
            connector-syslog)       enable_connector_syslog ;;
            connector-smtp)         enable_connector_smtp ;;
            connector-grpc)         enable_connector_grpc ;;
            replication)            enable_replication ;;
            cluster)                enable_cluster ;;
            otlp)                   enable_otlp ;;
            custom)                 _FEATURES+=(custom) ;;
        esac
    done
}

clean_env() {
    rm -f "$ENV_FILE"
}

# --- Utilities ---

wait_for_arca() {
    local compose="$1"
    local max_wait="${2:-30}"
    echo "Waiting for Arca server..."
    for i in $(seq 1 "$max_wait"); do
        if $compose exec -T arca /usr/local/bin/arca --help >/dev/null 2>&1; then
            break
        fi
        sleep 1
    done
    sleep 2  # brief extra settle time
}

wait_for_openbao() {
    local compose="$1"
    local max_wait="${2:-30}"
    echo "Waiting for OpenBAO..."
    for i in $(seq 1 "$max_wait"); do
        if $compose exec -T openbao bao status >/dev/null 2>&1; then
            break
        fi
        sleep 1
    done
}

wait_for_postgres() {
    local compose="$1"
    local max_wait="${2:-30}"
    echo "Waiting for PostgreSQL..."
    for i in $(seq 1 "$max_wait"); do
        if $compose exec -T postgres pg_isready -U arca >/dev/null 2>&1; then
            break
        fi
        sleep 1
    done
}

wait_for_redis() {
    local compose="$1"
    local max_wait="${2:-30}"
    echo "Waiting for Redis..."
    for i in $(seq 1 "$max_wait"); do
        if $compose exec -T redis-receiver redis-cli ping 2>/dev/null | grep -q PONG; then
            break
        fi
        sleep 1
    done
}

wait_for_nats() {
    local compose="$1"
    local max_wait="${2:-30}"
    echo "Waiting for NATS..."
    for i in $(seq 1 "$max_wait"); do
        if $compose exec -T nats-receiver sh -c 'nc -z localhost 4222' 2>/dev/null; then
            break
        fi
        sleep 1
    done
}

wait_for_mqtt() {
    local compose="$1"
    local max_wait="${2:-30}"
    echo "Waiting for MQTT broker..."
    for i in $(seq 1 "$max_wait"); do
        if $compose exec -T mqtt-receiver sh -c 'nc -z localhost 1883' 2>/dev/null; then
            break
        fi
        sleep 1
    done
}

wait_for_postgresql_receiver() {
    local compose="$1"
    local max_wait="${2:-30}"
    echo "Waiting for PostgreSQL receiver..."
    for i in $(seq 1 "$max_wait"); do
        if $compose exec -T postgresql-receiver pg_isready -U arca 2>/dev/null | grep -q "accepting"; then
            break
        fi
        sleep 1
    done
}

wait_for_mysql_receiver() {
    local compose="$1"
    local max_wait="${2:-60}"
    echo "Waiting for MySQL receiver..."
    for i in $(seq 1 "$max_wait"); do
        if $compose exec -T mysql-receiver mysqladmin ping -h localhost --silent 2>/dev/null; then
            break
        fi
        sleep 1
    done
}

wait_for_mongodb_receiver() {
    local compose="$1"
    local max_wait="${2:-30}"
    echo "Waiting for MongoDB receiver..."
    for i in $(seq 1 "$max_wait"); do
        if $compose exec -T mongodb-receiver mongosh --eval 'db.adminCommand("ping")' --quiet 2>/dev/null | grep -q "ok"; then
            break
        fi
        sleep 1
    done
}

_wait_for_container_healthy() {
    # Poll the Docker-reported health of a compose service without execing
    # into the container. Some services (notably RabbitMQ) crash if we exec
    # as root while their own startup is still initializing the Erlang cookie
    # file — using inspect avoids the race entirely.
    local compose="$1"
    local service="$2"
    local max_wait="${3:-60}"
    local cid
    cid=$($compose ps -q "$service" 2>/dev/null | head -n 1)
    if [[ -z "$cid" ]]; then
        echo "ERROR: service '$service' has no container; is it running?" >&2
        return 1
    fi
    for _ in $(seq 1 "$max_wait"); do
        local status
        status=$(docker inspect "$cid" --format '{{if .State.Health}}{{.State.Health.Status}}{{else}}no-healthcheck{{end}}' 2>/dev/null || echo "gone")
        case "$status" in
            healthy|no-healthcheck) return 0 ;;
            gone)
                echo "ERROR: container for '$service' disappeared" >&2
                docker logs "$cid" 2>&1 | tail -30 >&2 || true
                return 1
                ;;
        esac
        sleep 1
    done
    echo "ERROR: service '$service' did not become healthy within ${max_wait}s" >&2
    docker logs "$cid" 2>&1 | tail -30 >&2 || true
    return 1
}

wait_for_kafka_receiver() {
    local compose="$1"
    local max_wait="${2:-60}"
    echo "Waiting for Kafka broker..."
    _wait_for_container_healthy "$compose" kafka-receiver "$max_wait"
}

wait_for_amqp_receiver() {
    local compose="$1"
    local max_wait="${2:-60}"
    echo "Waiting for RabbitMQ..."
    _wait_for_container_healthy "$compose" amqp-receiver "$max_wait"
}

wait_for_elasticsearch_receiver() {
    local compose="$1"
    local max_wait="${2:-60}"
    echo "Waiting for Elasticsearch..."
    for i in $(seq 1 "$max_wait"); do
        if $compose exec -T elasticsearch-receiver sh -c 'curl -s http://localhost:9200/_cluster/health' 2>/dev/null | grep -q '"status"'; then
            break
        fi
        sleep 1
    done
}

wait_for_syslog_receiver() {
    local compose="$1"
    local max_wait="${2:-15}"
    echo "Waiting for syslog receiver..."
    for i in $(seq 1 "$max_wait"); do
        if $compose exec -T syslog-receiver sh -c 'nc -zu localhost 514' 2>/dev/null; then
            break
        fi
        sleep 1
    done
}

wait_for_smtp_receiver() {
    local compose="$1"
    local max_wait="${2:-30}"
    echo "Waiting for SMTP (mailpit) receiver..."
    _wait_for_container_healthy "$compose" smtp-receiver "$max_wait"
}

wait_for_grpc_receiver() {
    local compose="$1"
    local max_wait="${2:-30}"
    echo "Waiting for gRPC receiver..."
    _wait_for_container_healthy "$compose" grpc-receiver "$max_wait"
}

# --- Log viewing ---

# Detect once whether `date` is GNU coreutils (Linux) or BSD date (macOS).
# The two need different invocations to convert a UTC timestamp to local
# time, and this only needs to run once per script invocation.
if date --version >/dev/null 2>&1; then
    _DATE_IS_GNU=true
else
    _DATE_IS_GNU=false
fi

# Converts a single UTC ISO-8601 timestamp (e.g. "2026-07-07T14:23:01.123456Z"
# or "2026-07-07T14:23:01Z") to local wall-clock time formatted as
# "YYYY-MM-DD HH:MM:SS". Falls back to printing the input unchanged if
# parsing fails for any reason.
_utc_to_local_timestamp() {
    local ts="$1"
    local base="${ts%.*}"   # drop fractional seconds, if any
    base="${base%Z}"        # drop trailing Z, if still present (no fractional part)

    if $_DATE_IS_GNU; then
        date -d "${base}Z" '+%Y-%m-%d %H:%M:%S' 2>/dev/null || printf '%s' "$ts"
    else
        local epoch
        epoch="$(TZ=UTC date -j -f '%Y-%m-%dT%H:%M:%S' "$base" '+%s' 2>/dev/null)" || { printf '%s' "$ts"; return; }
        date -j -f '%s' "$epoch" '+%Y-%m-%d %H:%M:%S' 2>/dev/null || printf '%s' "$ts"
    fi
}

# Reads docker compose log lines from stdin and rewrites any UTC ISO-8601
# timestamp found in each line to local wall-clock time. Lines without a
# matching timestamp (e.g. nginx access/error log lines) pass through
# unchanged. Used by `bin/arca logs`, `bin/console logs`, `bin/cluster logs`.
localize_log_timestamps() {
    local ts_re='[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}(\.[0-9]+)?Z'
    local line
    while IFS= read -r line || [[ -n "$line" ]]; do
        if [[ "$line" =~ $ts_re ]]; then
            local match="${BASH_REMATCH[0]}"
            local local_ts
            local_ts="$(_utc_to_local_timestamp "$match")"
            line="${line/$match/$local_ts}"
        fi
        printf '%s\n' "$line"
    done
}

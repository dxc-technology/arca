#!/bin/sh
# Console startup: pick the connection mode, optionally enable HTTPS, start nginx.
#
# Direct mode (ARCA_ENDPOINT, or nothing): the browser calls Arca itself, so
# Arca must be reachable from every console user. ARCA_ENDPOINT replaces the
# config placeholder so the login screen hides the endpoint field.
#
# Proxy mode (ARCA_UPSTREAM): nginx forwards /arca-api/ to Arca, which then
# only needs to be reachable from this container. See "Proxy mode" in
# documentation/docs/guide/console.md.
#
# The placeholders only appear in the config assignment of index.html; the
# JS detection uses startsWith so sed never matches its own check.

set -u

HTML=/usr/share/nginx/html/index.html
HTTP_D=/etc/nginx/http.d

if [ -n "${ARCA_UPSTREAM:-}" ] && [ -n "${ARCA_ENDPOINT:-}" ]; then
    echo "ERROR: ARCA_UPSTREAM and ARCA_ENDPOINT are mutually exclusive:" >&2
    echo "ERROR: set ARCA_UPSTREAM for proxy mode, ARCA_ENDPOINT for direct mode." >&2
    exit 1
fi

if [ -n "${ARCA_ENDPOINT:-}" ]; then
    sed -i "s|ARCA_INJECT_ENDPOINT_HERE|${ARCA_ENDPOINT}|" "$HTML"
fi

# Generated files from an earlier proxy-mode start of this container.
rm -f -- "$HTTP_D/arca-proxy.conf" "$HTTP_D/arca-proxy.server"

if [ -n "${ARCA_UPSTREAM:-}" ]; then
    sign_endpoint="$(/usr/local/bin/arca-proxy-conf "$HTTP_D")" || exit 1
    sed -i "s|ARCA_INJECT_UPSTREAM_HERE|${sign_endpoint}|" "$HTML"
    echo "Console proxy mode: /arca-api/ -> $sign_endpoint"
fi

# CA material must not be picked as the server certificate. Match a "ca" *word*
# in the file name, never a bare substring: `arca-server.crt` — what
# `arca tls generate` writes — contains "ca" inside "arca", and a `*ca*` glob
# would skip the very file we are looking for.
is_ca_file() {
    case "${1##*/}" in
        ca.*|ca-*|ca_*|*-ca.*|*_ca.*|*-ca-*|*-ca_*|*_ca-*|*_ca_*) return 0 ;;
        *) return 1 ;;
    esac
}

# If TLS cert dir is mounted, find cert and key and enable HTTPS.
if [ -d /etc/nginx/certs ]; then
    cert=""
    key=""
    unreadable_key=""
    for f in /etc/nginx/certs/*.pem /etc/nginx/certs/*.crt; do
        [ -f "$f" ] || continue
        is_ca_file "$f" && continue
        if [ -z "$cert" ] && grep -q "CERTIFICATE" "$f" 2>/dev/null; then
            # Pick the first certificate file (prefer fullchain/server cert over CA)
            cert="$f"
        fi
    done
    for f in /etc/nginx/certs/*.pem /etc/nginx/certs/*.key; do
        [ -f "$f" ] || continue
        is_ca_file "$f" && continue
        # A private key is mode 0640 and owned by Arca's service group, so this
        # container reads it only through a supplementary group (`group_add` in
        # Compose, `fsGroup` in Kubernetes). Without it the file is there but
        # unreadable — remember that, so the failure is reported instead of
        # silently degrading to plain HTTP.
        if [ ! -r "$f" ]; then
            unreadable_key="$f"
            continue
        fi
        if [ -z "$key" ] && grep -q "PRIVATE KEY" "$f" 2>/dev/null; then
            key="$f"
        fi
    done
    if [ -n "$cert" ] && [ -n "$key" ]; then
        sed "s|/etc/nginx/certs/cert.pem|${cert}|;s|/etc/nginx/certs/key.pem|${key}|" \
            /etc/nginx/nginx-tls.conf > /etc/nginx/http.d/default.conf
        echo "Console TLS enabled: cert=$cert key=$key"
    elif [ -n "$unreadable_key" ]; then
        echo "WARNING: $unreadable_key is not readable by this container" >&2
        echo "WARNING: (running as uid $(id -u), groups $(id -G)) — serving plain HTTP." >&2
        echo "WARNING: Add Arca's service GID 65532 as a supplementary group:" >&2
        echo "WARNING:   compose: group_add: [\"65532\"]   k8s: fsGroup: 65532" >&2
    fi
fi

exec nginx -g 'daemon off;'

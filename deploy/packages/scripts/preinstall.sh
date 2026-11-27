#!/bin/sh
# Runs before the files are unpacked, on install and on upgrade alike: the
# arca system user must exist by then, so the package manager can give it
# /var/lib/arca and the group of /etc/arca.
set -e

if ! getent group arca >/dev/null; then
    groupadd --system arca
fi
if ! getent passwd arca >/dev/null; then
    useradd --system --gid arca --home-dir /var/lib/arca --no-create-home \
        --shell /usr/sbin/nologin --comment "Arca object storage" arca
fi

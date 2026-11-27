#!/bin/sh
# The data in /var/lib/arca and the arca user are always kept: a removed
# package must never take the objects with it. A purge (dpkg) also deletes
# /etc/arca/config.toml, which dpkg does by itself for a conffile.
set -e

if [ -d /run/systemd/system ]; then
    systemctl daemon-reload || true
fi

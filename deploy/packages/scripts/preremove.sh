#!/bin/sh
# Stops and disables the service only when the package is removed, never on
# an upgrade (dpkg: `upgrade`; rpm: 1 version left).
set -e

case "$1" in
    remove|0) ;;
    *) exit 0 ;;
esac

if [ -d /run/systemd/system ]; then
    systemctl stop arca.service || true
fi
if command -v systemctl >/dev/null 2>&1; then
    systemctl disable arca.service >/dev/null 2>&1 || true
fi

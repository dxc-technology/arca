#!/bin/sh
# Never enables, starts or restarts the service. A fresh install waits for
# the administrator to configure it, and an upgrade leaves the running
# server alone: restarting every node of a cluster at once, as unattended
# upgrades would, takes the whole cluster down.
#
# dpkg calls it with `configure <previous version>` (empty on a fresh
# install), rpm with the number of installed versions (1 fresh, 2 upgrade).
set -e

case "$1" in
    configure) if [ -z "${2:-}" ]; then action=install; else action=upgrade; fi ;;
    1) action=install ;;
    2) action=upgrade ;;
    *) exit 0 ;;
esac

if [ -d /run/systemd/system ]; then
    systemctl daemon-reload || true
fi

if [ "$action" = install ]; then
    cat <<'EOF'
Arca is installed but not started. Review /etc/arca/config.toml, then:
    systemctl enable --now arca
The first start generates the root credential. Show it, once, with:
    sudo -u arca arca credential initial
EOF
elif [ -d /run/systemd/system ] && systemctl is-active --quiet arca.service; then
    cat <<'EOF'
Arca was upgraded, but the running server still runs the previous version.
Restart it when convenient (in a cluster, one node at a time):
    systemctl restart arca
EOF
fi

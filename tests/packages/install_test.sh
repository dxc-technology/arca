#!/bin/sh
# Installs, upgrades and removes an Arca package inside a throwaway container
# of the distribution under test. Run by package_verify (bin/lib/packages.sh),
# never directly:
#
#   sh /install_test.sh <deb|rpm> <version> <older version>
#
# with the package of <version> at /packages/new.<format> and one of <older
# version> at /packages/old.<format>. Uses only dpkg or rpm, never apt or dnf:
# the packages have no dependency, so nothing is downloaded, and the maintainer
# scripts run exactly as a package manager would run them. The packages are
# not signed yet, so rpm gets --nosignature: rpm 6 refuses an unsigned package,
# while `dnf install ./file.rpm` only warns and skips the same check.
#
# No systemd runs in a container, so the scripts' service handling is not
# exercised here; their "never start, never restart" rule is what keeps them
# out of the way.

set -u

FORMAT="$1"
VERSION="$2"
OLDER="$3"
NEW="/packages/new.$FORMAT"
OLD="/packages/old.$FORMAT"

failures=0

fail() {
    echo "  FAIL  $*"
    failures=$((failures + 1))
}

check() {   # check <description> <command...>
    description="$1"
    shift
    if "$@" >/dev/null 2>&1; then
        echo "  ok    $description"
    else
        fail "$description"
    fi
}

check_eq() {    # check_eq <description> <expected> <actual>
    if [ "$2" = "$3" ]; then
        echo "  ok    $1"
    else
        fail "$1 (expected '$2', got '$3')"
    fi
}

# The package version as the package manager stores it: the prerelease
# separator becomes `~`, which sorts before the final release in both formats.
pkg_version() {     # pkg_version <semver>
    echo "$1" | sed 's/-/~/'
}

install_pkg() {     # install_pkg <file>; prints the scripts' output
    case "$FORMAT" in
        deb) dpkg -i "$1" 2>&1 ;;
        rpm) rpm -i --nosignature "$1" 2>&1 ;;
    esac
}

upgrade_pkg() {
    case "$FORMAT" in
        deb) dpkg -i "$1" 2>&1 ;;
        rpm) rpm -U --nosignature "$1" 2>&1 ;;
    esac
}

remove_pkg() {
    case "$FORMAT" in
        deb) dpkg -r arca 2>&1 ;;
        rpm) rpm -e arca 2>&1 ;;
    esac
}

installed_version() {
    case "$FORMAT" in
        deb) dpkg-query -W -f='${Version}' arca ;;
        rpm) rpm -q --qf '%{VERSION}-%{RELEASE}' arca ;;
    esac
}

# The files the package owns. Checked here rather than on disk where an image
# may skip them: the Debian and Ubuntu images exclude /usr/share/doc.
package_files() {
    case "$FORMAT" in
        deb) dpkg -L arca ;;
        rpm) rpm -ql arca ;;
    esac
}

mode_owner() {  # mode_owner <path>
    stat -c '%a %U:%G' "$1"
}

echo "==> Fresh install"
if ! output="$(install_pkg "$NEW")"; then
    echo "$output"
    fail "install $NEW"
    exit 1
fi
check_eq "installed version" "$(pkg_version "$VERSION")-1" "$(installed_version)"
check "arca --version runs" /usr/bin/arca --version
check_eq "arca --version reports the release" "arca $VERSION" "$(/usr/bin/arca --version)"
check "arca system user exists" getent passwd arca
uid="$(getent passwd arca | cut -d: -f3)"
check "arca user is a system account (uid $uid)" test "$uid" -lt 1000
check_eq "arca user has no login shell" "/usr/sbin/nologin" "$(getent passwd arca | cut -d: -f7)"
check_eq "binary mode" "755 root:root" "$(mode_owner /usr/bin/arca)"
check_eq "/etc/arca mode" "750 root:arca" "$(mode_owner /etc/arca)"
check_eq "config mode" "640 root:arca" "$(mode_owner /etc/arca/config.toml)"
check_eq "data directory mode" "750 arca:arca" "$(mode_owner /var/lib/arca)"
check "unit runs the packaged binary" grep -q '^ExecStart=/usr/bin/arca serve ' \
    /usr/lib/systemd/system/arca.service
check "unit never mentions /usr/local/bin in ExecStart" \
    sh -c '! grep -q "^ExecStart=/usr/local" /usr/lib/systemd/system/arca.service'
check "config points at the data directory" \
    grep -q '^data_dir = "/var/lib/arca"' /etc/arca/config.toml
files="$(package_files)"
for doc in LICENSE-AGPL-3.0 NOTICE THIRD-PARTY-NOTICES.md; do
    case "$files" in
        *"/usr/share/doc/arca/$doc"*) echo "  ok    package ships $doc" ;;
        *) fail "package ships $doc" ;;
    esac
done
case "$output" in
    *"systemctl enable --now arca"*) echo "  ok    install tells how to start Arca" ;;
    *) fail "install tells how to start Arca: $output" ;;
esac
remove_pkg >/dev/null || fail "remove after the fresh install"
if [ "$FORMAT" = deb ]; then
    dpkg --purge arca >/dev/null 2>&1 || fail "purge after the fresh install"
fi

echo "==> Upgrade from $OLDER, keeping the configuration and the data"
install_pkg "$OLD" >/dev/null || { fail "install $OLD"; exit 1; }
check_eq "older version installed" "$(pkg_version "$OLDER")-1" "$(installed_version)"
echo "# edited by the administrator" >> /etc/arca/config.toml
echo "object" > /var/lib/arca/blob
if ! output="$(upgrade_pkg "$NEW")"; then
    echo "$output"
    fail "upgrade to $NEW"
    exit 1
fi
check_eq "upgraded version" "$(pkg_version "$VERSION")-1" "$(installed_version)"
check "the edited configuration survives the upgrade" \
    grep -q '^# edited by the administrator' /etc/arca/config.toml
check "no configuration copy is left next to it" \
    sh -c '! ls /etc/arca/config.toml.* 2>/dev/null | grep -q .'
check "the data survives the upgrade" test -f /var/lib/arca/blob
check_eq "config mode after the upgrade" "640 root:arca" "$(mode_owner /etc/arca/config.toml)"
case "$output" in
    *"systemctl enable --now arca"*) fail "upgrade repeats the first-install hint: $output" ;;
    *) echo "  ok    upgrade does not repeat the first-install hint" ;;
esac

echo "==> Remove"
remove_pkg >/dev/null || fail "remove"
check "binary is gone" test ! -e /usr/bin/arca
check "unit is gone" test ! -e /usr/lib/systemd/system/arca.service
check "the data is kept" test -f /var/lib/arca/blob
check "the arca user is kept" getent passwd arca
case "$FORMAT" in
    deb)
        check "remove keeps the configuration" test -f /etc/arca/config.toml
        dpkg --purge arca >/dev/null 2>&1 || fail "purge"
        check "purge deletes the configuration" test ! -e /etc/arca/config.toml
        check "purge keeps the data" test -f /var/lib/arca/blob
        ;;
    rpm)
        check "remove saves the edited configuration" test -f /etc/arca/config.toml.rpmsave
        ;;
esac

# A host that ran the binary by hand (deployment guide) has a config no
# package owns. Both formats keep it and set the packaged one aside; dpkg
# asks first, so a non-interactive install needs --force-confold, the command
# the deployment guide gives.
echo "==> Install over a manual install"
mkdir -p /etc/arca     # a dpkg purge removed it
echo "# manual config" > /etc/arca/config.toml
case "$FORMAT" in
    deb) output="$(dpkg -i --force-confold "$NEW" 2>&1 </dev/null)" ;;
    rpm) output="$(rpm -i --nosignature "$NEW" 2>&1)" ;;
esac || { echo "$output"; fail "install over a manual install"; }
check "the manual configuration is kept" grep -qx '# manual config' /etc/arca/config.toml
case "$FORMAT" in
    deb) check "the packaged configuration is set aside" test -f /etc/arca/config.toml.dpkg-dist ;;
    rpm) check "the packaged configuration is set aside" test -f /etc/arca/config.toml.rpmnew ;;
esac
check "the data is still there" test -f /var/lib/arca/blob

if [ "$failures" -ne 0 ]; then
    echo "$failures check(s) failed"
    exit 1
fi
echo "All checks passed"

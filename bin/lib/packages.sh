# Shared library for Arca's .deb and .rpm packages: their file names, how
# they are built from a release archive and how they are tested.
#
# Sourced by the publish-images GitHub Actions workflow, bin/build
# (`bin/build --packages`, to try them locally) and bin/lib/release.sh.
# Requires docker and tar.
#
# A package is always built from the release archive that binary_archive
# (bin/lib/images.sh) took from the scanned image, so it carries exactly the
# released binary, never a separate build. nfpm runs from its own pinned
# image (docker/Dockerfile.nfpm); the definition and the maintainer scripts
# live in deploy/packages/.
#
# Usage:
#   package_file_names <version> <arch>      the .deb and .rpm of one platform
#   package_build <archive> <version> <arch> <outdir>
#                                            build both packages of an archive
#   package_verify <dir> <version> <arch>    install, upgrade and remove the
#                                            packages in dir on every
#                                            distribution of PACKAGE_TEST_DISTROS

PACKAGE_NFPM_IMAGE="arca-nfpm"

# Test-only images: unpinned on purpose, like every test image. The oldest
# and the newest of each family the packages promise to support.
PACKAGE_TEST_DISTROS=(debian:stable-slim ubuntu:latest almalinux:8 almalinux:latest fedora:latest)

_package_arch_known() {     # _package_arch_known <arch>
    case "$1" in
        amd64|arm64) return 0 ;;
        *) echo "Error: unknown package architecture '$1' (amd64 or arm64)" >&2; return 1 ;;
    esac
}

# The two package files of one platform, .deb first. Debian names the
# architectures like Go (amd64, arm64), rpm like the kernel (x86_64,
# aarch64); the version stays the release's own, prerelease included.
package_file_names() {  # package_file_names <version> <arch>
    local version="$1" arch="$2" rpm_arch
    _package_arch_known "$arch" || return 1
    case "$arch" in
        amd64) rpm_arch=x86_64 ;;
        arm64) rpm_arch=aarch64 ;;
    esac
    echo "arca_${version}_${arch}.deb"
    echo "arca-${version}-1.${rpm_arch}.rpm"
}

# The unit the packages ship: deploy/systemd/arca.service with the binary in
# /usr/bin, where a package installs it (/usr/local belongs to the
# administrator). Fails if the unit no longer has the line to rewrite.
_package_unit() {   # _package_unit <unit file>
    if ! grep -q '^ExecStart=/usr/local/bin/arca ' "$1"; then
        echo "Error: $1 has no 'ExecStart=/usr/local/bin/arca ' line to rewrite" >&2
        return 1
    fi
    sed 's#^ExecStart=/usr/local/bin/arca #ExecStart=/usr/bin/arca #' "$1"
}

# Build the .deb and the .rpm of a release archive (arca-*-linux-<arch>.tar.gz)
# into outdir. The archive's own directory name does not need to match the
# version: package_verify builds an older package from the same archive.
package_build() {   # package_build <archive> <version> <arch> <outdir>
    local archive="$1" version="$2" arch="$3" outdir="$4"
    local root stage pkg names binary rc=0
    _package_arch_known "$arch" || return 1
    root="$(git rev-parse --show-toplevel)" || return 1
    names="$(package_file_names "$version" "$arch")" || return 1
    stage="$(mktemp -d)"
    pkg="$stage/pkg"
    mkdir -p "$pkg" "$outdir"
    outdir="$(cd "$outdir" && pwd)"

    if ! tar -xzf "$archive" -C "$stage"; then
        echo "Error: cannot extract $archive" >&2
        rm -rf "$stage"
        return 1
    fi
    binary="$(find "$stage" -mindepth 2 -maxdepth 2 -path "*/arca-*-linux-$arch/arca" -type f)"
    if [[ -z "$binary" || "$(wc -l <<< "$binary")" -ne 1 ]]; then
        echo "Error: $archive has no single arca-*-linux-$arch/arca binary" >&2
        rm -rf "$stage"
        return 1
    fi
    cp "$binary" "$pkg/arca" &&
        cp "${binary%/arca}/LICENSE-AGPL-3.0" "${binary%/arca}/NOTICE" \
            "${binary%/arca}/THIRD-PARTY-NOTICES.md" "$pkg/" &&
        cp "$root/deploy/packages/nfpm.yaml" "$pkg/" &&
        cp -R "$root/deploy/packages/scripts" "$pkg/scripts" &&
        cp "$root/deploy/config/arca.toml" "$pkg/config.toml" &&
        _package_unit "$root/deploy/systemd/arca.service" > "$pkg/arca.service" || rc=1

    if [[ "$rc" -eq 0 ]]; then
        echo "==> Building the nfpm image..."
        docker buildx build --load -q -t "$PACKAGE_NFPM_IMAGE" - \
            < "$root/docker/Dockerfile.nfpm" >/dev/null || rc=1
    fi
    if [[ "$rc" -eq 0 ]]; then
        local format file
        for format in deb rpm; do
            file="$(grep "\.$format\$" <<< "$names")"
            echo "==> Building $file..."
            docker run --rm --user "$(id -u):$(id -g)" \
                -v "$pkg:/pkg:ro" -v "$outdir:/out" -w /pkg \
                -e "ARCA_PKG_VERSION=$version" -e "ARCA_PKG_ARCH=$arch" \
                "$PACKAGE_NFPM_IMAGE" package --config nfpm.yaml \
                --packager "$format" --target "/out/$file" >/dev/null || { rc=1; break; }
        done
        if [[ "$rc" -ne 0 ]]; then
            while IFS= read -r file; do rm -f -- "$outdir/$file"; done <<< "$names"
        fi
    fi
    rm -rf "$stage"
    return "$rc"
}

# A release older than <version>, for the upgrade test: the first prerelease
# of a final release, so the test also proves a prerelease sorts before its
# final release; for a prerelease, a version older than any release.
_package_older_version() {  # _package_older_version <version>
    if [[ "$1" == *-* ]]; then
        echo "0.0.1"
    else
        echo "$1-rc.0"
    fi
}

# Install, upgrade and remove the packages of one platform on every test
# distribution, natively (no emulation in CI: each architecture has its own
# runner). dir holds the release archive and the packages of <version>; the
# older package the upgrade starts from is built here, from the same archive.
package_verify() {  # package_verify <dir> <version> <arch>
    local dir="$1" version="$2" arch="$3"
    local root older work names old_names distro rc=0
    _package_arch_known "$arch" || return 1
    root="$(git rev-parse --show-toplevel)" || return 1
    dir="$(cd "$dir" && pwd)" || return 1
    names="$(package_file_names "$version" "$arch")" || return 1
    older="$(_package_older_version "$version")"
    old_names="$(package_file_names "$older" "$arch")"
    work="$(mktemp -d)"
    if ! package_build "$dir/arca-$version-linux-$arch.tar.gz" "$older" "$arch" "$work"; then
        rm -rf "$work"
        return 1
    fi

    local format new old
    for distro in "${PACKAGE_TEST_DISTROS[@]}"; do
        case "$distro" in
            debian:*|ubuntu:*) format=deb ;;
            *) format=rpm ;;
        esac
        new="$(grep "\.$format\$" <<< "$names")"
        old="$(grep "\.$format\$" <<< "$old_names")"
        echo "==> Testing $new on $distro ($arch)..."
        if ! docker run --rm --pull always --platform "linux/$arch" \
                -v "$dir/$new:/packages/new.$format:ro" \
                -v "$work/$old:/packages/old.$format:ro" \
                -v "$root/tests/packages/install_test.sh:/install_test.sh:ro" \
                "$distro" sh /install_test.sh "$format" "$version" "$older"; then
            echo "Error: $new failed on $distro ($arch)" >&2
            rc=1
        fi
    done
    rm -rf "$work"
    return "$rc"
}

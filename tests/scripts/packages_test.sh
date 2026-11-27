#!/usr/bin/env bash
# Unit tests for bin/lib/packages.sh (the .deb and .rpm packages). Run them
# with `bin/test scripts`, which executes this file in a throwaway container.
#
# `docker` is a shell function that records its arguments and plays nfpm: no
# daemon is involved. The real packages are built and installed by
# package_verify, in the release pipeline and in `bin/build --packages`.

set -uo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
LIB="$ROOT/bin/lib/packages.sh"

passed=0
failed=0

run_test() {    # run_test <function>
    local output
    if output="$( ("$1") 2>&1 )"; then
        echo "  PASS  $1"
        passed=$((passed + 1))
    else
        echo "  FAIL  $1"
        echo "$output" | sed 's/^/        /'
        failed=$((failed + 1))
    fi
}

assert_eq() {   # assert_eq <expected> <actual> [message]
    if [[ "$1" != "$2" ]]; then
        echo "${3:-assertion failed}"
        echo "  expected: $(printf '%q' "$1")"
        echo "  actual:   $(printf '%q' "$2")"
        return 1
    fi
}

assert_contains() {     # assert_contains <haystack> <needle>
    if [[ "$1" != *"$2"* ]]; then
        echo "expected to find: $2"
        echo "in: $1"
        return 1
    fi
}

assert_fails() {    # assert_fails <command...>
    if "$@" >/dev/null 2>&1; then
        echo "expected failure: $*"
        return 1
    fi
}

# A scratch repository with the files package_build reads from the tree.
new_repo() {
    cd "$(mktemp -d)" || exit 1
    git init -q
    mkdir -p deploy/packages/scripts deploy/config deploy/systemd docker
    cp "$ROOT/deploy/packages/nfpm.yaml" deploy/packages/
    cp "$ROOT"/deploy/packages/scripts/*.sh deploy/packages/scripts/
    cp "$ROOT/deploy/config/arca.toml" deploy/config/
    cp "$ROOT/deploy/systemd/arca.service" deploy/systemd/
    cp "$ROOT/docker/Dockerfile.nfpm" docker/
}

# A release archive shaped like binary_archive's.
new_archive() {     # new_archive <version> <arch>; prints its path
    local stage name="arca-$1-linux-$2"
    stage="$(mktemp -d)"
    mkdir -p "$stage/$name"
    echo "binary $2" > "$stage/$name/arca"
    chmod +x "$stage/$name/arca"
    for f in LICENSE-AGPL-3.0 NOTICE THIRD-PARTY-NOTICES.md; do
        echo "$f" > "$stage/$name/$f"
    done
    tar -C "$stage" -czf "$stage/$name.tar.gz" "$name"
    echo "$stage/$name.tar.gz"
}

# Records every docker call (one argument per line, then `--`) to
# $DOCKER_LOG. `docker run` plays nfpm: it keeps a listing of the staging
# directory and the unit it was given in $STAGE_SEEN, and writes the --target
# file into the /out mount, unless NFPM_FAILS names the packager to fail.
mock_docker() {
    DOCKER_LOG="$(mktemp)"
    STAGE_SEEN="$(mktemp -d)"
    NFPM_FAILS=""
    docker() {
        printf '%s\n' "$@" -- >> "$DOCKER_LOG"
        [[ "$1" == run ]] || return 0
        local pkg="" out="" target="" packager="" prev=""
        local arg
        for arg in "$@"; do
            case "$prev" in
                -v) case "$arg" in
                        *:/pkg:ro) pkg="${arg%:/pkg:ro}" ;;
                        *:/out) out="${arg%:/out}" ;;
                    esac ;;
                --target) target="${arg#/out/}" ;;
                --packager) packager="$arg" ;;
            esac
            prev="$arg"
        done
        [[ "$packager" == "$NFPM_FAILS" ]] && return 1
        (cd "$pkg" && find . -type f | sort) > "$STAGE_SEEN/files"
        cp "$pkg/arca.service" "$STAGE_SEEN/arca.service"
        cp "$pkg/arca" "$STAGE_SEEN/arca"
        echo "$packager package" > "$out/$target"
    }
}

source "$LIB"

# --- package_file_names ------------------------------------------------------

test_file_names_use_each_formats_architecture_names() {
    assert_eq $'arca_1.2.3_amd64.deb\narca-1.2.3-1.x86_64.rpm' "$(package_file_names 1.2.3 amd64)" &&
    assert_eq $'arca_1.2.3_arm64.deb\narca-1.2.3-1.aarch64.rpm' "$(package_file_names 1.2.3 arm64)"
}

test_file_names_keep_the_prerelease() {
    assert_eq $'arca_1.2.3-rc.1_amd64.deb\narca-1.2.3-rc.1-1.x86_64.rpm' \
        "$(package_file_names 1.2.3-rc.1 amd64)"
}

test_file_names_reject_an_unknown_architecture() {
    assert_fails package_file_names 1.2.3 riscv64
}

# --- _package_unit -----------------------------------------------------------

test_unit_runs_the_binary_from_usr_bin() {
    local unit
    unit="$(_package_unit "$ROOT/deploy/systemd/arca.service")" || return 1
    assert_contains "$unit" $'\nExecStart=/usr/bin/arca serve --config-path /etc/arca/config.toml\n' &&
    assert_eq "" "$(grep '^ExecStart=/usr/local' <<< "$unit")"
}

test_unit_changes_nothing_but_the_exec_start_line() {
    local unit original
    original="$ROOT/deploy/systemd/arca.service"
    unit="$(_package_unit "$original")" || return 1
    assert_eq "$(wc -l < "$original")" "$(wc -l <<< "$unit")" &&
    assert_eq "$(grep -v '^ExecStart=' "$original")" "$(grep -v '^ExecStart=' <<< "$unit")"
}

test_unit_fails_when_the_exec_start_line_moved() {
    local unit
    unit="$(mktemp)"
    printf '[Service]\nExecStart=/opt/arca/arca serve\n' > "$unit"
    assert_fails _package_unit "$unit"
}

# --- _package_older_version --------------------------------------------------

test_older_version_of_a_final_release_is_its_first_prerelease() {
    assert_eq "1.2.3-rc.0" "$(_package_older_version 1.2.3)"
}

test_older_version_of_a_prerelease_predates_every_release() {
    assert_eq "0.0.1" "$(_package_older_version 1.2.3-rc.2)"
}

# --- package_build -----------------------------------------------------------

test_build_writes_both_packages_from_the_archive() {
    new_repo
    mock_docker
    local archive out
    archive="$(new_archive 1.2.3 arm64)"
    out="$(mktemp -d)"
    package_build "$archive" 1.2.3 arm64 "$out" >/dev/null || return 1
    assert_eq $'arca-1.2.3-1.aarch64.rpm\narca_1.2.3_arm64.deb' "$(ls "$out" | sort)" &&
    assert_eq "deb package" "$(cat "$out/arca_1.2.3_arm64.deb")" &&
    assert_eq "rpm package" "$(cat "$out/arca-1.2.3-1.aarch64.rpm")" &&
    # The binary is the archive's, never a fresh build.
    assert_eq "binary arm64" "$(cat "$STAGE_SEEN/arca")"
}

test_build_stages_every_file_the_definition_lists() {
    new_repo
    mock_docker
    local out
    out="$(mktemp -d)"
    package_build "$(new_archive 1.2.3 amd64)" 1.2.3 amd64 "$out" >/dev/null || return 1
    local f
    for f in ./arca ./arca.service ./config.toml ./nfpm.yaml ./LICENSE-AGPL-3.0 ./NOTICE \
            ./THIRD-PARTY-NOTICES.md ./scripts/preinstall.sh ./scripts/postinstall.sh \
            ./scripts/preremove.sh ./scripts/postremove.sh; do
        assert_contains "$(cat "$STAGE_SEEN/files")" "$f" || return 1
    done
    # Every src the definition names is in the staging directory.
    local src
    while IFS= read -r src; do
        assert_contains "$(cat "$STAGE_SEEN/files")" "$src" || return 1
    done < <(sed -n 's/^ *\(- \)\{0,1\}src: *\(\.\/.*\)$/\2/p; s/^ *[a-z]*install: *\(\.\/.*\)$/\1/p; s/^ *[a-z]*remove: *\(\.\/.*\)$/\1/p' \
        "$ROOT/deploy/packages/nfpm.yaml")
    assert_contains "$(cat "$STAGE_SEEN/arca.service")" "ExecStart=/usr/bin/arca serve"
}

test_build_passes_version_and_architecture_to_nfpm() {
    new_repo
    mock_docker
    package_build "$(new_archive 1.2.3 amd64)" 1.2.3-rc.1 amd64 "$(mktemp -d)" >/dev/null || return 1
    local log
    log="$(cat "$DOCKER_LOG")"
    assert_contains "$log" $'-e\nARCA_PKG_VERSION=1.2.3-rc.1\n-e\nARCA_PKG_ARCH=amd64' &&
    assert_contains "$log" $'--packager\ndeb\n--target\n/out/arca_1.2.3-rc.1_amd64.deb' &&
    assert_contains "$log" $'--packager\nrpm\n--target\n/out/arca-1.2.3-rc.1-1.x86_64.rpm' &&
    # nfpm writes as the caller, never root-owned files in the output.
    assert_contains "$log" $'--user\n'"$(id -u):$(id -g)" &&
    # From the pinned image, built from its Dockerfile.
    assert_contains "$log" $'build\n--load\n-q\n-t\narca-nfpm\n-'
}

test_build_leaves_nothing_when_nfpm_fails() {
    new_repo
    mock_docker
    NFPM_FAILS=rpm
    local out
    out="$(mktemp -d)"
    assert_fails package_build "$(new_archive 1.2.3 amd64)" 1.2.3 amd64 "$out" &&
    assert_eq "" "$(ls "$out")"
}

test_build_refuses_an_archive_of_another_architecture() {
    new_repo
    mock_docker
    local out
    out="$(mktemp -d)"
    assert_fails package_build "$(new_archive 1.2.3 amd64)" 1.2.3 arm64 "$out" &&
    assert_eq "" "$(ls "$out")" &&
    assert_eq "" "$(cat "$DOCKER_LOG")"
}

test_build_refuses_an_unreadable_archive() {
    new_repo
    mock_docker
    local bad
    bad="$(mktemp)"
    echo "not a tarball" > "$bad"
    assert_fails package_build "$bad" 1.2.3 amd64 "$(mktemp -d)"
}

# --- maintainer scripts ------------------------------------------------------
# Run with a fake systemctl that records its calls and reports the service
# active; /run/systemd/system cannot be faked here, so only the paths without
# systemd and the argument dispatch are covered. The packages are installed
# for real by package_verify.

run_script() {  # run_script <script> <args...>; prints its output
    local bin
    bin="$(mktemp -d)"
    SYSTEMCTL_LOG="$(mktemp)"
    export SYSTEMCTL_LOG
    printf '#!/bin/sh\necho "$@" >> "$SYSTEMCTL_LOG"\n' > "$bin/systemctl"
    chmod +x "$bin/systemctl"
    PATH="$bin:$PATH" sh "$ROOT/deploy/packages/scripts/$1" "${@:2}"
}

test_postinstall_hints_on_a_fresh_install_only() {
    assert_contains "$(run_script postinstall.sh configure '')" "systemctl enable --now arca" &&
    assert_contains "$(run_script postinstall.sh 1)" "systemctl enable --now arca" &&
    assert_eq "" "$(run_script postinstall.sh configure 1.2.2)" &&
    assert_eq "" "$(run_script postinstall.sh 2)"
}

test_postinstall_ignores_other_dpkg_actions() {
    assert_eq "" "$(run_script postinstall.sh abort-upgrade 1.2.2)"
}

test_postinstall_never_starts_or_restarts_the_service() {
    local s
    for s in configure 1 2; do
        run_script postinstall.sh "$s" >/dev/null || return 1
        assert_eq "" "$(grep -E 'start|restart|enable' "$SYSTEMCTL_LOG")" || return 1
    done
}

test_preremove_disables_only_on_removal() {
    run_script preremove.sh remove || return 1
    assert_contains "$(cat "$SYSTEMCTL_LOG")" "disable arca.service" || return 1
    run_script preremove.sh 0 || return 1
    assert_contains "$(cat "$SYSTEMCTL_LOG")" "disable arca.service" || return 1
    run_script preremove.sh upgrade 1.2.4 || return 1
    assert_eq "" "$(cat "$SYSTEMCTL_LOG")" || return 1
    run_script preremove.sh 1 || return 1
    assert_eq "" "$(cat "$SYSTEMCTL_LOG")"
}

# -----------------------------------------------------------------------------

echo "==> bin/lib/packages.sh, deploy/packages/scripts"
for t in $(declare -F | awk '{print $3}' | grep '^test_'); do
    run_test "$t"
done

echo ""
echo "$passed passed, $failed failed"
(( failed == 0 ))

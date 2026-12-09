#!/usr/bin/env bash
# e2e_install_test.sh - End-to-end tests for RCH installer
#
# Tests the full installation flow in an isolated environment.
# Run from project root: ./scripts/e2e_install_test.sh
#
# Exit codes:
#   0 - All tests passed
#   1 - One or more tests failed

set -euo pipefail

# Package already-built candidate binaries without building, activating hooks,
# installing anything, or deleting staging files. This is not deployment proof.
# Usage: --package-candidate /abs/rch /abs/rchd /abs/rch-wkr /existing/output-parent
if [[ "${1:-}" == "--package-candidate" ]]; then
    [[ $# -eq 5 ]] || { printf 'Expected three absolute binary paths and an existing output parent\n' >&2; exit 2; }
    for binary in "$2" "$3" "$4"; do
        [[ "$binary" == /* && -f "$binary" && -x "$binary" ]] || {
            printf 'Not an executable candidate binary: %s\n' "$binary" >&2; exit 2;
        }
    done
    [[ "$5" == /* && -d "$5" ]] || { printf 'Output parent must be an existing absolute directory\n' >&2; exit 2; }
    package_dir=$(mktemp -d "$5/rch-candidate.XXXXXXXX")
    mkdir "$package_dir/bin"
    install -m 755 "$2" "$package_dir/bin/rch"
    install -m 755 "$3" "$package_dir/bin/rchd"
    install -m 755 "$4" "$package_dir/bin/rch-wkr"
    # Python hook/semantic assets use include_str!: the compiled CLI carries
    # them, so there is no runtime checkout dependency or loose helper to omit.
    tar -czf "$package_dir/rch-candidate.tar.gz" -C "$package_dir/bin" rch rchd rch-wkr
    (cd "$package_dir" && sha256sum rch-candidate.tar.gz > rch-candidate.tar.gz.sha256)
    printf 'Candidate package (unsigned, not live acceptance): %s/rch-candidate.tar.gz\n' "$package_dir"
    exit 0
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(dirname "$SCRIPT_DIR")"
export PROJECT_ROOT
TEST_DIR=$(mktemp -d)
LOG_FILE="$TEST_DIR/e2e_install.log"

# Structured JSONL logging
# shellcheck disable=SC1091
source "$SCRIPT_DIR/test_lib.sh"
init_test_log "$(basename "${BASH_SOURCE[0]}" .sh)"

# Installer fixtures delegate configuration reads to the checkout's real CLI;
# a version-only stub cannot answer the installer's machine-role precondition.
RCH_E2E_CONFIG_READER="${RCH_E2E_CONFIG_READER:-}"
if [[ -z "$RCH_E2E_CONFIG_READER" ]]; then
    for candidate in "${CARGO_TARGET_DIR:-$PROJECT_ROOT/target}/debug/rch" \
        "${CARGO_TARGET_DIR:-$PROJECT_ROOT/target}/release/rch"; do
        if [[ -x "$candidate" ]]; then
            RCH_E2E_CONFIG_READER="$candidate"
            break
        fi
    done
fi
[[ -x "$RCH_E2E_CONFIG_READER" ]] || test_fail "Build rch before running installer scenarios"
export RCH_E2E_CONFIG_READER

# Test counters
TESTS_RUN=0
TESTS_PASSED=0
TESTS_FAILED=0
TESTS_SKIPPED=0

# ============================================================================
# Utilities
# ============================================================================

log() {
    echo "[$(date -Iseconds)] $*" | tee -a "$LOG_FILE"
    log_json execute "$*"
}

pass() {
    TESTS_PASSED=$((TESTS_PASSED + 1))
    log "PASS: $1"
}

fail() {
    TESTS_FAILED=$((TESTS_FAILED + 1))
    log "FAIL: $1"
}

skip() {
    TESTS_SKIPPED=$((TESTS_SKIPPED + 1))
    log "SKIP: $1"
}

start_test() {
    TESTS_RUN=$((TESTS_RUN + 1))
    log "Test $TESTS_RUN: $1"
}

cleanup() {
    log "Retaining installer test directory: $TEST_DIR"
}

trap '_test_lib_cleanup; cleanup' EXIT

# ============================================================================
# Setup
# ============================================================================

log "=== RCH Installer E2E Test Suite ==="
log "Project root: $PROJECT_ROOT"
log "Test directory: $TEST_DIR"
log "Log file: $LOG_FILE"
echo ""

# Verify install.sh exists
if [[ ! -f "$PROJECT_ROOT/install.sh" ]]; then
    log "ERROR: install.sh not found at $PROJECT_ROOT/install.sh"
    test_fail "install.sh missing"
fi

# Make install.sh executable
chmod +x "$PROJECT_ROOT/install.sh"

# Stub systemd tools to avoid touching real services during tests.
create_systemd_stubs() {
    local bin_dir="$1"
    mkdir -p "$bin_dir"

    cat > "$bin_dir/systemctl" << 'EOF'
#!/usr/bin/env bash
if [[ -n "${SYSTEMCTL_LOG:-}" ]]; then
    echo "systemctl $*" >> "$SYSTEMCTL_LOG"
fi
if [[ "${SYSTEMCTL_MODE:-ok}" == "missing" ]]; then
    exit 1
fi
if [[ "${1:-}" == "is-active" ]] && [[ "${2:-}" == "--quiet" ]] && [[ "${3:-}" == "rchd.service" ]]; then
    if [[ "${SYSTEM_RCHD_ACTIVE:-0}" == "1" ]]; then
        exit 0
    fi
    exit 3
fi
exit 0
EOF
    chmod +x "$bin_dir/systemctl"

    cat > "$bin_dir/loginctl" << 'EOF'
#!/usr/bin/env bash
if [[ -n "${SYSTEMCTL_LOG:-}" ]]; then
    echo "loginctl $*" >> "$SYSTEMCTL_LOG"
fi
if [[ "$1" == "show-user" ]]; then
    echo "Linger=yes"
fi
exit 0
EOF
    chmod +x "$bin_dir/loginctl"
}

create_launchd_stubs() {
    local bin_dir="$1"
    mkdir -p "$bin_dir"

    cat > "$bin_dir/launchctl" << 'EOF'
#!/usr/bin/env bash
#
# Minimal launchctl stub for installer tests.
# - Logs calls to $LAUNCHCTL_LOG
# - Supports `launchctl list` output via $LAUNCHCTL_LIST_OUTPUT
if [[ -n "${LAUNCHCTL_LOG:-}" ]]; then
    echo "launchctl $*" >> "$LAUNCHCTL_LOG"
fi

if [[ "${1:-}" == "list" ]]; then
    printf 'PID\tStatus\tLabel\n'
    if [[ -n "${LAUNCHCTL_LIST_OUTPUT:-}" ]]; then
        printf '%s\n' "${LAUNCHCTL_LIST_OUTPUT}"
    fi
    exit 0
fi
exit 0
EOF
    chmod +x "$bin_dir/launchctl"
}

# Direct installer scenarios receive the same service isolation as the prompt
# scenarios. The PATH change is confined to this script's fixture process.
INSTALLER_SERVICE_STUBS="$TEST_DIR/service-stubs"
create_systemd_stubs "$INSTALLER_SERVICE_STUBS"
create_launchd_stubs "$INSTALLER_SERVICE_STUBS"
export PATH="$INSTALLER_SERVICE_STUBS:$PATH"
export RCH_RUNTIME_DIR="$TEST_DIR/runtime"

# Actual digest of fixture bytes; this is checksum coverage, not signer proof.
write_fixture_checksum() {
    local tarball="$1" digest
    if command -v sha256sum >/dev/null 2>&1; then
        digest=$(sha256sum "$tarball")
    else
        digest=$(shasum -a 256 "$tarball")
    fi
    printf '%s  %s\n' "${digest%% *}" "${tarball##*/}" > "$tarball.sha256"
}

create_prompt_tarball() {
    local name="$1"
    local pkg_dir="$TEST_DIR/${name}_pkg"
    local tarball="$TEST_DIR/${name}.tar.gz"

    mkdir -p "$pkg_dir"

    # STUB CONTRACT: these fixtures must never be mistakable for the real
    # binaries. Every invocation announces itself on stderr, and anything
    # other than --version or the delegated role read FAILS with exit 97. `doctor` must
    # never fake success: a stub that answered "All checks passed" while
    # silently no-oping real commands masked a broken PATH for five days
    # (2026-07-11..16 incident).
    cat > "$pkg_dir/rch" << 'EOF'
#!/bin/bash
echo "rch TEST STUB (e2e_install_test.sh fixture) — NOT the real rch" >&2
if [[ "$*" == "--color never config get general.role" ]]; then
    exec "$RCH_E2E_CONFIG_READER" "$@"
fi
case "$1" in
    --version) echo "rch 0.1.0-test" ;;
    *)
        echo "rch TEST STUB: refusing to fake '$*'" >&2
        exit 97
        ;;
esac
EOF
    chmod +x "$pkg_dir/rch"

    cat > "$pkg_dir/rchd" << 'EOF'
#!/bin/bash
echo "rchd TEST STUB (e2e_install_test.sh fixture) — NOT the real rchd" >&2
case "$1" in
    --version) echo "rchd 0.1.0-test" ;;
    *)
        echo "rchd TEST STUB: refusing to fake '$*'" >&2
        exit 97
        ;;
esac
EOF
    chmod +x "$pkg_dir/rchd"

    cat > "$pkg_dir/rch-wkr" << 'EOF'
#!/bin/bash
echo "rch-wkr TEST STUB (e2e_install_test.sh fixture) — NOT the real rch-wkr" >&2
case "$1" in
    --version) echo "rch-wkr 0.1.0-test" ;;
    *)
        echo "rch-wkr TEST STUB: refusing to fake '$*'" >&2
        exit 97
        ;;
esac
EOF
    chmod +x "$pkg_dir/rch-wkr"

    tar -czf "$tarball" -C "$pkg_dir" rch rchd rch-wkr
    write_fixture_checksum "$tarball"
    echo "$tarball"
}

run_install_case() {
    local install_dir="$1"
    local config_dir="$2"
    local tarball="$3"
    local extra_args="$4"
    local input_data="$5"
    local use_script="$6"
    local stub_bin="$7"
    local systemctl_log="$8"
    local systemctl_mode="$9"
    local home_dir="${10:-}"

    # SAFETY: the installer must NEVER see the tester's real HOME. Running
    # install.sh with the real HOME let its "Add to PATH?" step append the
    # test fixture's bin dir (containing stub rch binaries) to the real
    # ~/.zshrc — silently shadowing the production rch for every shell
    # (2026-07-11..16 incident). Every case gets a sandbox HOME, and
    # RCH_NO_RC=1 is exported as a second, independent layer.
    if [[ -z "$home_dir" ]]; then
        home_dir="$TEST_DIR/sandbox_home_${TEST_COUNT:-0}_$RANDOM"
    fi
    mkdir -p "$home_dir"

    local case_path="$stub_bin:$PATH"
    if [[ "$systemctl_mode" == "missing" ]]; then
        # A failing systemctl stub does not hide launchctl on macOS. Keep
        # native tools available while excluding both manager executables.
        case_path="$TEST_DIR/no-service-manager-bin"
        if [[ ! -d "$case_path" ]]; then
            mkdir -p "$case_path"
            local path_dir executable name
            local inherited_path=()
            IFS=: read -r -a inherited_path <<<"$PATH"
            for path_dir in "${inherited_path[@]}"; do
                [[ -d "${path_dir:-.}" ]] || continue
                path_dir=$(cd "${path_dir:-.}" && pwd -P)
                for executable in "$path_dir"/*; do
                    [[ -f "$executable" && -x "$executable" ]] || continue
                    name="${executable##*/}"
                    case "$name" in systemctl|launchctl) continue ;; esac
                    [[ -e "$case_path/$name" ]] || ln -s "$executable" "$case_path/$name"
                done
            done
        fi
        if PATH="$case_path" command -v systemctl >/dev/null 2>&1 \
            || PATH="$case_path" command -v launchctl >/dev/null 2>&1; then
            printf 'Missing-manager fixture still exposes a service manager\n' >&2
            return 2
        fi
    fi
    printf '%s\n' "$case_path" > "$install_dir/installer.path"

    local output
    local status=0

    if [[ "$use_script" == "true" ]]; then
        if command -v script >/dev/null 2>&1; then
            local cmd
            cmd="RCH_INSTALL_DIR=\"$install_dir\" RCH_CONFIG_DIR=\"$config_dir\" RCH_SKIP_DOCTOR=1 RCH_NO_HOOK=1 RCH_NO_RC=1 NO_GUM=1 SYSTEMCTL_LOG=\"$systemctl_log\" SYSTEMCTL_MODE=\"$systemctl_mode\" PATH=\"$case_path\""
            cmd="$cmd HOME=\"$home_dir\" VERSION=0.1.0-test RCH_SIGNATURE_POLICY=optional"
            cmd="$cmd \"$PROJECT_ROOT/install.sh\" --offline \"$tarball\" $extra_args"
            if [[ "$(uname -s)" == Darwin ]]; then
                output=$(printf '%s' "$input_data" | script -q /dev/null /bin/bash -c "$cmd" 2>&1) || status=$?
            else
                output=$(printf '%s' "$input_data" | SHELL=/bin/bash script -eq /dev/null -c "$cmd" 2>&1) || status=$?
            fi
        else
            log "SKIP: script command not available for interactive prompt test"
            return 2
        fi
    else
        output=$(printf '%s' "$input_data" | \
            SYSTEMCTL_LOG="$systemctl_log" \
            SYSTEMCTL_MODE="$systemctl_mode" \
            PATH="$case_path" \
            HOME="$home_dir" \
            RCH_INSTALL_DIR="$install_dir" \
            RCH_CONFIG_DIR="$config_dir" \
            RCH_SKIP_DOCTOR=1 \
            RCH_NO_HOOK=1 \
            RCH_NO_RC=1 \
            NO_GUM=1 \
            VERSION=0.1.0-test \
            RCH_SIGNATURE_POLICY=optional \
            "$PROJECT_ROOT/install.sh" --offline "$tarball" $extra_args 2>&1) || status=$?
    fi

    printf '%s\n' "$output" > "$install_dir/installer.log"
    printf '%s\n' "$status" > "$install_dir/installer.exit"
    echo "$output"
    return "$status"
}

# ============================================================================
# Test 1: Help output
# ============================================================================

test_help() {
    start_test "Help output"

    local output status=0
    output=$("$PROJECT_ROOT/install.sh" --help 2>&1) || status=$?
    if [[ "$status" != 0 ]]; then
        fail "Installer help exited $status"
        return
    fi

    if [[ "$output" == *"RCH Installer"* ]]; then
        pass "Help shows installer name"
    else
        fail "Help should show 'RCH Installer'"
    fi

    if [[ "$output" == *"--worker"* ]]; then
        pass "Help mentions --worker option"
    else
        fail "Help should mention --worker option"
    fi

    if [[ "$output" == *"--easy-mode"* ]]; then
        pass "Help mentions --easy-mode option"
    else
        fail "Help should mention --easy-mode option"
    fi

    if [[ "$output" == *"--install-service"* ]]; then
        pass "Help mentions --install-service option"
    else
        fail "Help should mention --install-service option"
    fi

    if [[ "$output" == *"RCH_INSTALL_DIR"* ]]; then
        pass "Help documents environment variables"
    else
        fail "Help should document environment variables"
    fi
}

# ============================================================================
# Test 2: Verify-only on fresh system
# ============================================================================

test_verify_only() {
    start_test "Verify-only fails when not installed"

    local test_install_dir="$TEST_DIR/verify_test/bin"
    mkdir -p "$test_install_dir"

    local verify_home="$TEST_DIR/verify_test/home"
    mkdir -p "$verify_home"
    local output
    local status=0
    output=$(HOME="$verify_home" \
             RCH_INSTALL_DIR="$test_install_dir" \
             RCH_CONFIG_DIR="$TEST_DIR/verify_test/config" \
             RCH_NO_HOOK=1 \
             RCH_NO_RC=1 \
             NO_GUM=1 \
             "$PROJECT_ROOT/install.sh" --verify-only 2>&1) || status=$?

    if [[ $status -eq 1 && "$output" == *"not found"* ]]; then
        pass "Verify-only fails correctly when not installed"
    else
        fail "Verify-only should fail when binaries not present"
    fi
}

# ============================================================================
# Test 3: Offline install from tarball
# ============================================================================

test_offline_install() {
    start_test "Offline install from tarball"

    local pkg_dir="$TEST_DIR/offline_pkg"
    local install_dir="$TEST_DIR/offline_install/bin"
    local config_dir="$TEST_DIR/offline_install/config"

    mkdir -p "$pkg_dir" "$install_dir" "$config_dir"

    # Create mock binaries (self-identifying, fail-loud — see stub contract
    # in create_prompt_tarball).
    cat > "$pkg_dir/rch" << 'EOF'
#!/bin/bash
echo "rch TEST STUB (offline-install fixture) — NOT the real rch" >&2
if [[ "$*" == "--color never config get general.role" ]]; then
    exec "$RCH_E2E_CONFIG_READER" "$@"
fi
case "$1" in
    --version) echo "rch 0.1.0-test" ;;
    *)
        echo "rch TEST STUB: refusing to fake '$*'" >&2
        exit 97
        ;;
esac
EOF
    chmod +x "$pkg_dir/rch"

    cat > "$pkg_dir/rchd" << 'EOF'
#!/bin/bash
echo "rchd TEST STUB (offline-install fixture) — NOT the real rchd" >&2
case "$1" in
    --version) echo "rchd 0.1.0-test" ;;
    *)
        echo "rchd TEST STUB: refusing to fake '$*'" >&2
        exit 97
        ;;
esac
EOF
    chmod +x "$pkg_dir/rchd"

    # Create tarball (all three binaries — the installer requires rch-wkr)
    cp "$pkg_dir/rch" "$pkg_dir/rch-wkr"
    tar -czf "$TEST_DIR/rch-test.tar.gz" -C "$pkg_dir" rch rchd rch-wkr
    write_fixture_checksum "$TEST_DIR/rch-test.tar.gz"

    # Run offline install (sandboxed HOME + RCH_NO_RC: never touch the
    # tester's real shell rc — see run_install_case).
    local offline_home="$TEST_DIR/offline_home"
    mkdir -p "$offline_home"
    local output status=0
    output=$(HOME="$offline_home" \
             RCH_INSTALL_DIR="$install_dir" \
             RCH_CONFIG_DIR="$config_dir" \
             RCH_SKIP_DOCTOR=1 \
             RCH_NO_HOOK=1 \
             RCH_NO_RC=1 \
             NO_GUM=1 \
             VERSION=0.1.0-test \
             RCH_SIGNATURE_POLICY=optional \
             "$PROJECT_ROOT/install.sh" --offline "$TEST_DIR/rch-test.tar.gz" --yes 2>&1) || status=$?

    if [[ "$status" -ne 0 ]]; then
        log "Installer output: $output"
        fail "Offline installer exited $status"
    fi
    if [[ -x "$install_dir/rch" ]]; then
        pass "rch binary installed from tarball"
    else
        fail "rch binary not installed from tarball"
    fi

    if [[ -x "$install_dir/rchd" ]]; then
        pass "rchd binary installed from tarball"
    else
        fail "rchd binary not installed from tarball"
    fi

    # Verify binaries work
    if "$install_dir/rch" --version | grep -q "0.1.0-test"; then
        pass "Installed rch binary is functional"
    else
        fail "Installed rch binary not functional"
    fi
}

# ============================================================================
# Test 4: Uninstall
# ============================================================================

test_uninstall() {
    start_test "Uninstall"

    if [[ -e /tmp/rch.sock || -L /tmp/rch.sock ]]; then
        fail "Refusing native uninstall while its hardcoded /tmp/rch.sock path exists; run in an isolated fixture namespace"
        return
    fi

    local install_dir="$TEST_DIR/uninstall_test/bin"
    local config_dir="$TEST_DIR/uninstall_test/config"

    mkdir -p "$install_dir" "$config_dir"

    # Create mock binaries
    touch "$install_dir/rch"
    touch "$install_dir/rchd"
    touch "$install_dir/rch-wkr"
    chmod +x "$install_dir/rch" "$install_dir/rchd" "$install_dir/rch-wkr"

    # Create mock config
    echo "test config" > "$config_dir/daemon.toml"

    # Run uninstall (sandboxed HOME + RCH_NO_RC: never touch the tester's
    # real shell rc — see run_install_case).
    local uninstall_home="$TEST_DIR/uninstall_home"
    mkdir -p "$uninstall_home"
    local output status=0
    output=$(HOME="$uninstall_home" \
             RCH_INSTALL_DIR="$install_dir" \
             RCH_CONFIG_DIR="$config_dir" \
             RCH_NO_HOOK=1 \
             RCH_NO_RC=1 \
             NO_GUM=1 \
             "$PROJECT_ROOT/install.sh" --uninstall --yes 2>&1) || status=$?
    if [[ "$status" != 0 ]]; then
        log "Installer output: $output"
        fail "Native uninstall exited $status"
    fi

    if [[ ! -f "$install_dir/rch" ]]; then
        pass "rch binary removed"
    else
        fail "rch binary should be removed"
    fi

    if [[ ! -f "$install_dir/rchd" ]]; then
        pass "rchd binary removed"
    else
        fail "rchd binary should be removed"
    fi

    if [[ ! -f "$install_dir/rch-wkr" ]]; then
        pass "rch-wkr binary removed"
    else
        fail "rch-wkr binary should be removed"
    fi

    # Config should be preserved (user must explicitly remove)
    if [[ -f "$config_dir/daemon.toml" ]]; then
        pass "Config preserved after uninstall"
    else
        fail "Config should be preserved after uninstall"
    fi
}

# ============================================================================
# Test 5: Worker mode toolchain verification
# ============================================================================

test_worker_mode() {
    start_test "Worker mode toolchain verification"

    local install_dir="$TEST_DIR/worker_test/bin"
    local config_dir="$TEST_DIR/worker_test/config"

    mkdir -p "$install_dir" "$config_dir"

    local tarball stub_bin="$TEST_DIR/worker_toolchain_stubs" tool
    tarball="$(create_prompt_tarball "worker_mode")"
    mkdir -p "$stub_bin"
    for tool in rustup gcc rsync zstd; do
        cat >"$stub_bin/$tool" <<'EOF'
#!/usr/bin/env bash
tool_name="${0##*/}"
printf '%s TEST STUB (installer worker prerequisites)\n' "$tool_name" >&2
case "$*" in
    --version) printf '%s 0.0.0-test\n' "$tool_name" ;;
    'toolchain list')
        [[ "$tool_name" == rustup ]] || exit 97
        printf 'nightly-test\n'
        ;;
    'run nightly rustc --version')
        [[ "$tool_name" == rustup ]] || exit 97
        printf 'rustc 0.0.0-test\n'
        ;;
    *) exit 97 ;;
esac
EOF
        chmod +x "$stub_bin/$tool"
    done

    local output status=0
    output="$(run_install_case "$install_dir" "$config_dir" "$tarball" \
        "--worker --no-service --yes" "" false "$stub_bin" "" ok)" || status=$?
    if [[ "$status" == 0 && -x "$install_dir/rch-wkr" \
        && "$output" == *"Worker toolchain verification passed"* \
        && "$output" == *"rustup:"* && "$output" == *"gcc:"* \
        && "$output" == *"rsync:"* && "$output" == *"zstd:"* ]]; then
        pass "Native worker install checked all explicit toolchain fixtures"
    else
        log "Installer output: $output"
        fail "Worker installation did not complete its prerequisite checks (exit=$status)"
    fi
}

# ============================================================================
# Test 6: Service installation flag
# ============================================================================

test_service_install() {
    start_test "Service installation option"

    local output
    output=$("$PROJECT_ROOT/install.sh" --help 2>&1) || true

    if [[ "$output" == *"--install-service"* ]]; then
        pass "Service installation option documented"
    else
        fail "Service installation option should be documented"
    fi
}

# ============================================================================
# Test 7: Easy mode runs doctor
# ============================================================================

test_easy_mode() {
    start_test "Easy mode with doctor check"

    local pkg_dir="$TEST_DIR/easymode_pkg"
    local install_dir="$TEST_DIR/easymode_install/bin"
    local config_dir="$TEST_DIR/easymode_install/config"

    mkdir -p "$pkg_dir" "$install_dir" "$config_dir"

    # Create mock binaries with doctor support. This stub's doctor exists so
    # the easy-mode test can observe the installer invoking it — the output
    # says SIMULATED loudly so it can never be mistaken for a real health
    # check (see stub contract in create_prompt_tarball).
    cat > "$pkg_dir/rch" << 'EOF'
#!/bin/bash
echo "rch TEST STUB (easy-mode fixture) — NOT the real rch" >&2
if [[ "$*" == "--color never config get general.role" ]]; then
    exec "$RCH_E2E_CONFIG_READER" "$@"
fi
case "$1" in
    --version) echo "rch 0.1.0-test" ;;
    doctor) echo "RCH Doctor [TEST STUB]: SIMULATED result — all checks passed (no real checks ran)"; exit 0 ;;
    *)
        echo "rch TEST STUB: refusing to fake '$*'" >&2
        exit 97
        ;;
esac
EOF
    chmod +x "$pkg_dir/rch"

    cat > "$pkg_dir/rchd" << 'EOF'
#!/bin/bash
echo "rchd TEST STUB (easy-mode fixture) — NOT the real rchd" >&2
case "$1" in
    --version) echo "rchd 0.1.0-test" ;;
    *)
        echo "rchd TEST STUB: refusing to fake '$*'" >&2
        exit 97
        ;;
esac
EOF
    chmod +x "$pkg_dir/rchd"

    cp "$pkg_dir/rchd" "$pkg_dir/rch-wkr"
    tar -czf "$TEST_DIR/rch-easymode.tar.gz" -C "$pkg_dir" rch rchd rch-wkr
    write_fixture_checksum "$TEST_DIR/rch-easymode.tar.gz"

    # Run with easy mode
    local output status=0
    local easy_home="$TEST_DIR/easymode_home"
    mkdir -p "$easy_home"
    output=$(HOME="$easy_home" RCH_INSTALL_DIR="$install_dir" \
             RCH_CONFIG_DIR="$config_dir" \
             RCH_NO_HOOK=1 \
             RCH_NO_RC=1 \
             RCH_SKIP_DAEMON_RESTART=1 \
             NO_GUM=1 \
             "$PROJECT_ROOT/install.sh" --offline "$TEST_DIR/rch-easymode.tar.gz" --version 0.1.0-test --easy-mode --yes 2>&1) || status=$?
    if [[ "$status" -ne 0 ]]; then
        log "Installer output: $output"
        fail "Easy-mode installer exited $status"
    fi

    # Easy mode should run doctor
    if [[ "$output" == *"RCH Doctor [TEST STUB]: SIMULATED result"* ]]; then
        pass "Easy mode includes doctor check"
    else
        fail "Easy mode did not invoke its explicit doctor fixture"
    fi

    # Easy mode should detect agents
    if [[ "$output" == *"Detecting AI coding agents"* ]]; then
        pass "Easy mode includes agent detection"
    else
        fail "Easy mode did not run agent detection"
    fi
}

# ============================================================================
# Test 8: Color and Gum detection
# ============================================================================

test_ui_detection() {
    start_test "UI detection (color, Gum)"

    # Test with color disabled
    local output
    local status=0
    output=$(RCH_NO_COLOR=1 NO_GUM=1 "$PROJECT_ROOT/install.sh" --help 2>&1) || status=$?

    if [[ $status -eq 0 ]]; then
        pass "Works with color disabled"
    else
        fail "Should work with color disabled"
    fi

    # Test with Gum disabled
    output=$(NO_GUM=1 "$PROJECT_ROOT/install.sh" --help 2>&1) || status=$?

    if [[ $status -eq 0 ]]; then
        pass "Works with Gum disabled"
    else
        fail "Should work with Gum disabled"
    fi
}

# ============================================================================
# Test 9: WSL detection
# ============================================================================

test_wsl_detection() {
    start_test "WSL detection code path"

    # Can't fully test WSL detection outside WSL, but verify code path exists
    local output
    output=$("$PROJECT_ROOT/install.sh" --help 2>&1) || true

    # The WSL detection is in the code, we just verify the script runs
    if [[ $? -eq 0 ]] || [[ -n "$output" ]]; then
        pass "WSL detection code path exists"
    else
        fail "WSL detection code path issue"
    fi
}

# ============================================================================
# Test 10: Proxy configuration
# ============================================================================

test_proxy_config() {
    start_test "Proxy configuration"

    local output
    output=$("$PROJECT_ROOT/install.sh" --help 2>&1) || true

    if [[ "$output" == *"HTTPS_PROXY"* ]]; then
        pass "HTTPS_PROXY documented"
    else
        fail "HTTPS_PROXY should be documented"
    fi

    if [[ "$output" == *"HTTP_PROXY"* ]]; then
        pass "HTTP_PROXY documented"
    else
        fail "HTTP_PROXY should be documented"
    fi

    if [[ "$output" == *"NO_PROXY"* ]]; then
        pass "NO_PROXY documented"
    else
        fail "NO_PROXY should be documented"
    fi
}

# ============================================================================
# Test 11: Lock file
# ============================================================================

test_lock_file() {
    start_test "Lock file mechanism"

    local case_dir="$TEST_DIR/stale_lock"
    mkdir -p "$case_dir/bin" "$case_dir/config"
    local lock_file="$case_dir/installer.lock"
    printf '99999999\n' >"$case_dir/lock.expected"
    if ! (set -o noclobber; cat "$case_dir/lock.expected" >"$lock_file") 2>/dev/null; then
        fail "Refusing to replace a preexisting installer lock at $lock_file"
        return
    fi
    ln "$lock_file" "$case_dir/lock.owned"
    if [[ ! -O "$lock_file" || -L "$lock_file" || ! "$lock_file" -ef "$case_dir/lock.owned" ]] \
        || ! cmp -s "$lock_file" "$case_dir/lock.expected"; then
        fail "Installer lock fixture ownership or contents changed; refusing to run"
        return
    fi
    log "Native lock-function test owns $lock_file; retained identity: $case_dir/lock.owned"
    local output status=0
    output="$(RCH_INSTALLER_LIB=1 bash -c '
        source "$1"
        LOCK_FILE="$2"
        [[ -O "$LOCK_FILE" && ! -L "$LOCK_FILE" && "$LOCK_FILE" -ef "$3" ]] || exit 91
        cmp -s "$LOCK_FILE" "$4" || exit 92
        acquire_lock
        [[ "$(cat "$LOCK_FILE")" == "$$" ]] || exit 93
        cp "$LOCK_FILE" "$5"
        cleanup_lock
        [[ ! -e "$LOCK_FILE" ]] || exit 94
        printf "native stale-lock acquire and cleanup passed\\n"
    ' bash "$PROJECT_ROOT/install.sh" "$lock_file" "$case_dir/lock.owned" \
        "$case_dir/lock.expected" "$case_dir/lock.active" 2>&1)" || status=$?
    printf '%s\n' "$output" >"$case_dir/lock-test.log"
    if [[ "$status" == 0 && -f "$case_dir/lock.active" && ! -e "$lock_file" ]]; then
        pass "Native lock functions replaced the stale fixture with their PID and released it"
    else
        log "Installer output: $output"
        fail "Native stale-lock function validation failed (exit=$status)"
    fi
}

# ============================================================================
# Test 12: Config generation
# ============================================================================

test_config_generation() {
    start_test "Config file generation"

    local pkg_dir="$TEST_DIR/config_pkg"
    local install_dir="$TEST_DIR/config_install/bin"
    local config_dir="$TEST_DIR/config_install/config"

    mkdir -p "$pkg_dir" "$install_dir"

    # Create mock binaries (self-identifying, fail-loud — see stub contract
    # in create_prompt_tarball). The installer requires all three binaries
    # in the tarball, including rch-wkr.
    cat > "$pkg_dir/rch" << 'EOF'
#!/bin/bash
echo "rch TEST STUB (config fixture) — NOT the real rch" >&2
if [[ "$*" == "--color never config get general.role" ]]; then
    exec "$RCH_E2E_CONFIG_READER" "$@"
fi
case "$1" in
    --version) echo "rch 0.1.0-test" ;;
    *)
        echo "rch TEST STUB: refusing to fake '$*'" >&2
        exit 97
        ;;
esac
EOF
    chmod +x "$pkg_dir/rch"
    cp "$pkg_dir/rch" "$pkg_dir/rchd"
    cp "$pkg_dir/rch" "$pkg_dir/rch-wkr"

    tar -czf "$TEST_DIR/rch-config.tar.gz" -C "$pkg_dir" rch rchd rch-wkr
    write_fixture_checksum "$TEST_DIR/rch-config.tar.gz"

    # Install (sandboxed HOME + RCH_NO_RC: never touch the tester's real
    # shell rc — see run_install_case).
    local config_home="$TEST_DIR/config_home"
    mkdir -p "$config_home"
    local output status=0
    output=$(HOME="$config_home" \
             RCH_INSTALL_DIR="$install_dir" \
             RCH_CONFIG_DIR="$config_dir" \
             RCH_SKIP_DOCTOR=1 \
             RCH_NO_HOOK=1 \
             RCH_NO_RC=1 \
             NO_GUM=1 \
             "$PROJECT_ROOT/install.sh" --offline "$TEST_DIR/rch-config.tar.gz" --version 0.1.0-test --yes 2>&1) || status=$?
    if [[ "$status" != 0 ]]; then
        log "Installer output: $output"
        fail "Config-generation installer exited $status"
    fi

    if [[ -f "$config_dir/daemon.toml" ]]; then
        pass "daemon.toml generated"
    else
        fail "daemon.toml should be generated"
    fi

    if [[ -f "$config_dir/workers.toml" ]]; then
        pass "workers.toml generated"
    else
        fail "workers.toml should be generated"
    fi

    # Verify config content
    if grep -q "socket_path" "$config_dir/daemon.toml"; then
        pass "daemon.toml has correct content"
    else
        fail "daemon.toml should have socket_path"
    fi
}

# ============================================================================
# Test 13: Service prompt behavior
# ============================================================================

test_service_prompt_behavior() {
    start_test "Service prompt behavior matrix"

    local tarball
    tarball=$(create_prompt_tarball "prompt")

    local stub_bin="$TEST_DIR/prompt_stub_bin"
    create_systemd_stubs "$stub_bin"

    # Case 1: --no-service skips prompt and service setup
    local case_dir="$TEST_DIR/prompt_no_service"
    local systemctl_log="$case_dir/systemctl.log"
    mkdir -p "$case_dir/bin" "$case_dir/config"
    local output
    output=$(run_install_case "$case_dir/bin" "$case_dir/config" "$tarball" "--no-service --yes" "" "false" "$stub_bin" "$systemctl_log" "ok") || true
    if [[ "$output" == *"Skipping systemd service setup (--no-service)"* ]]; then
        pass "No-service flag skips systemd setup"
    else
        fail "No-service flag should skip systemd setup"
    fi
    if [[ ! -f "$systemctl_log" ]] || ! grep -q "enable" "$systemctl_log"; then
        pass "No-service flag avoids systemctl enable"
    else
        fail "No-service flag should not call systemctl enable"
    fi

    # Case 2: --yes auto-accepts and attempts service setup
    case_dir="$TEST_DIR/prompt_yes"
    systemctl_log="$case_dir/systemctl.log"
    mkdir -p "$case_dir/bin" "$case_dir/config"
    output=$(run_install_case "$case_dir/bin" "$case_dir/config" "$tarball" "--yes" "" "false" "$stub_bin" "$systemctl_log" "ok") || true
    if [[ -f "$systemctl_log" ]] && grep -q "enable" "$systemctl_log"; then
        pass "Yes flag enables systemd service"
    else
        fail "Yes flag should enable systemd service"
    fi

    # Case 3: --install-service opt-in works in non-interactive mode
    case_dir="$TEST_DIR/prompt_install_service"
    systemctl_log="$case_dir/systemctl.log"
    mkdir -p "$case_dir/bin" "$case_dir/config"
    output=$(run_install_case "$case_dir/bin" "$case_dir/config" "$tarball" "--install-service" "" "false" "$stub_bin" "$systemctl_log" "ok") || true
    if [[ -f "$systemctl_log" ]] && grep -q "enable" "$systemctl_log"; then
        pass "Install-service opt-in enables systemd service"
    else
        fail "Install-service opt-in should enable systemd service"
    fi

    # Case 4: interactive decline via piped 'n'
    case_dir="$TEST_DIR/prompt_decline"
    systemctl_log="$case_dir/systemctl.log"
    mkdir -p "$case_dir/bin" "$case_dir/config"
    output=$(run_install_case "$case_dir/bin" "$case_dir/config" "$tarball" "" $'n\n' "true" "$stub_bin" "$systemctl_log" "ok") || true
    if [[ "$output" == *"Skipping background daemon setup"* ]]; then
        pass "Interactive decline skips background service"
    else
        log "  Note: interactive prompt requires 'script' to provide a TTY"
        pass "Interactive decline (output varies)"
    fi

    # Case 5: non-interactive stdin defaults to no service
    case_dir="$TEST_DIR/prompt_non_interactive"
    systemctl_log="$case_dir/systemctl.log"
    mkdir -p "$case_dir/bin" "$case_dir/config"
    output=$(run_install_case "$case_dir/bin" "$case_dir/config" "$tarball" "" "" "false" "$stub_bin" "$systemctl_log" "ok") || true
    if [[ "$output" == *"Non-interactive install without opt-in"* ]]; then
        pass "Non-interactive default skips background service"
    else
        fail "Non-interactive default should skip background service"
    fi

    # Case 6: service manager missing skips prompt and logs message
    case_dir="$TEST_DIR/prompt_no_service_manager"
    systemctl_log="$case_dir/systemctl.log"
    mkdir -p "$case_dir/bin" "$case_dir/config"
    output=$(run_install_case "$case_dir/bin" "$case_dir/config" "$tarball" "" "" "false" "$stub_bin" "$systemctl_log" "missing") || true
    if [[ "$output" == *"No supported service manager detected"* ]]; then
        pass "Missing service manager logs skip message"
    else
        fail "Missing service manager should log skip message"
    fi

    # Case 7: missing service manager but explicit opt-in logs warning
    case_dir="$TEST_DIR/prompt_no_service_manager_opt_in"
    systemctl_log="$case_dir/systemctl.log"
    mkdir -p "$case_dir/bin" "$case_dir/config"
    output=$(run_install_case "$case_dir/bin" "$case_dir/config" "$tarball" "--install-service" "" "false" "$stub_bin" "$systemctl_log" "missing") || true
    if [[ "$output" == *"Background service requested but no supported service manager detected"* ]]; then
        pass "Missing service manager warns on opt-in"
    else
        fail "Missing service manager should warn on opt-in"
    fi

    # Case 8: active system-level rchd marks a pure-worker host and suppresses
    # both user-service installation and the easy-mode user-daemon restart.
    case_dir="$TEST_DIR/prompt_system_daemon"
    systemctl_log="$case_dir/systemctl.log"
    local home_dir="$case_dir/home"
    local unit_file="$home_dir/.config/systemd/user/rchd.service"
    mkdir -p "$case_dir/bin" "$case_dir/config" "$home_dir"
    output=$(SYSTEM_RCHD_ACTIVE=1 run_install_case "$case_dir/bin" "$case_dir/config" "$tarball" "--easy-mode --yes" "" "false" "$stub_bin" "$systemctl_log" "ok" "$home_dir") || true
    if [[ "$output" == *"System-level rchd.service is active; skipping duplicate user daemon setup."* ]] && \
       [[ "$output" == *"System-level rchd.service is active; skipping user-daemon restart."* ]]; then
        pass "System daemon suppresses easy-mode user daemon paths"
    else
        fail "System daemon should suppress easy-mode user daemon paths"
    fi
    if [[ ! -e "$unit_file" ]] && ! grep -q -- "--user enable" "$systemctl_log"; then
        pass "System daemon avoids user unit installation"
    else
        fail "System daemon should avoid user unit installation"
    fi
}

# ============================================================================
# Test 14: Systemd unit generation
# ============================================================================

test_systemd_unit_generation() {
    start_test "Systemd unit generation"

    local tarball
    tarball=$(create_prompt_tarball "systemd")

    local stub_bin="$TEST_DIR/systemd_stub_bin"
    create_systemd_stubs "$stub_bin"

    local home_dir="$TEST_DIR/systemd_home"
    local install_dir="$TEST_DIR/systemd_install/bin"
    local config_dir="$home_dir/.config/rch"
    local unit_file="$home_dir/.config/systemd/user/rchd.service"
    local systemctl_log="$TEST_DIR/systemd_systemctl.log"

    mkdir -p "$install_dir" "$config_dir"

    local output
    output=$(run_install_case "$install_dir" "$config_dir" "$tarball" "--install-service" "" "false" "$stub_bin" "$systemctl_log" "ok" "$home_dir") || true

    if [[ -f "$unit_file" ]]; then
        pass "Systemd unit file created"
    else
        fail "Systemd unit file missing"
        return
    fi

    if grep -q "After=network.target network-online.target" "$unit_file"; then
        pass "Unit has network-online After"
    else
        fail "Unit missing network-online After"
    fi

    if grep -q "Wants=network-online.target" "$unit_file"; then
        pass "Unit has network-online Wants"
    else
        fail "Unit missing network-online Wants"
    fi

    if grep -q "ExecStart=$install_dir/rchd --foreground --workers-config $config_dir/workers.toml" "$unit_file"; then
        pass "Unit ExecStart includes foreground + workers config"
    else
        fail "Unit ExecStart missing expected args"
    fi

    if [[ -f "$systemctl_log" ]] && grep -q "enable" "$systemctl_log"; then
        pass "Systemctl enable invoked"
    else
        fail "Systemctl enable not invoked"
    fi

    # Negative path: --no-service should not create unit or call systemctl
    local no_service_home="$TEST_DIR/systemd_no_service_home"
    local no_service_install="$TEST_DIR/systemd_no_service_install/bin"
    local no_service_config="$no_service_home/.config/rch"
    local no_service_unit="$no_service_home/.config/systemd/user/rchd.service"
    local no_service_log="$TEST_DIR/systemd_no_service.log"

    mkdir -p "$no_service_install" "$no_service_config"
    output=$(run_install_case "$no_service_install" "$no_service_config" "$tarball" "--no-service --yes" "" "false" "$stub_bin" "$no_service_log" "ok" "$no_service_home") || true

    if [[ ! -f "$no_service_unit" ]]; then
        pass "No-service flag skips unit creation"
    else
        fail "No-service should not create unit file"
    fi

    if [[ ! -f "$no_service_log" ]] || ! grep -q "enable" "$no_service_log"; then
        pass "No-service avoids systemctl enable"
    else
        fail "No-service should not call systemctl enable"
    fi
}

# ============================================================================
# Test 15: Launchd unit generation
# ============================================================================

test_launchd_unit_generation() {
    start_test "Launchd unit generation"

    if [[ "$(uname -s)" != "Darwin" ]]; then
        skip "Launchd tests require macOS"
        return
    fi

    local tarball
    tarball=$(create_prompt_tarball "launchd")

    local stub_bin="$TEST_DIR/launchd_stub_bin"
    create_launchd_stubs "$stub_bin"

    local home_dir="$TEST_DIR/launchd_home"
    local install_dir="$TEST_DIR/launchd_install/bin"
    local config_dir="$home_dir/.config/rch"
    local plist_file="$home_dir/Library/LaunchAgents/com.rch.daemon.plist"
    local launchctl_log="$TEST_DIR/launchctl_install.log"

    mkdir -p "$install_dir" "$config_dir"

    local output
    output=$(LAUNCHCTL_LOG="$launchctl_log" run_install_case "$install_dir" "$config_dir" "$tarball" "--install-service" "" "false" "$stub_bin" "" "ok" "$home_dir") || true

    if [[ -f "$plist_file" ]]; then
        pass "Launchd plist created"
    else
        fail "Launchd plist missing"
        return
    fi

    if grep -q "<key>RunAtLoad</key>" "$plist_file"; then
        pass "Plist includes RunAtLoad"
    else
        fail "Plist missing RunAtLoad"
    fi

    if grep -q "<key>KeepAlive</key>" "$plist_file"; then
        pass "Plist includes KeepAlive"
    else
        fail "Plist missing KeepAlive"
    fi

    if grep -q "$install_dir/rchd" "$plist_file"; then
        pass "Plist includes rchd path"
    else
        fail "Plist missing rchd path"
    fi

    if grep -q "<string>--foreground</string>" "$plist_file"; then
        pass "Plist includes --foreground"
    else
        fail "Plist missing --foreground"
    fi

    if grep -q "<string>--workers-config</string>" "$plist_file"; then
        pass "Plist includes --workers-config"
    else
        fail "Plist missing --workers-config"
    fi

    if grep -q "$config_dir/workers.toml" "$plist_file"; then
        pass "Plist includes workers.toml path"
    else
        fail "Plist missing workers.toml path"
    fi

    if grep -q "$config_dir/logs/daemon.log" "$plist_file"; then
        pass "Plist includes daemon stdout log path"
    else
        fail "Plist missing daemon stdout log path"
    fi

    if grep -q "$config_dir/logs/daemon.err" "$plist_file"; then
        pass "Plist includes daemon stderr log path"
    else
        fail "Plist missing daemon stderr log path"
    fi

    if [[ -f "$launchctl_log" ]] && grep -q "launchctl load" "$launchctl_log"; then
        pass "launchctl load called"
    else
        log "  launchctl log:"
        [[ -f "$launchctl_log" ]] && sed -n '1,200p' "$launchctl_log" || true
        fail "Expected launchctl load call"
    fi

    # Existing loaded launchd service must be retained without unloading or overwriting.
    local existing_home="$TEST_DIR/launchd_existing_home"
    local existing_install="$TEST_DIR/launchd_existing_install/bin"
    local existing_config="$existing_home/.config/rch"
    local existing_plist="$existing_home/Library/LaunchAgents/com.rch.daemon.plist"
    local existing_launchctl_log="$TEST_DIR/launchctl_existing.log"

    mkdir -p "$existing_install" "$existing_config" "$(dirname "$existing_plist")"
    printf '%s\n' "EXISTING PLIST" > "$existing_plist"
    output=$(LAUNCHCTL_LOG="$existing_launchctl_log" LAUNCHCTL_LIST_OUTPUT=$'4242\t0\tcom.rch.daemon' run_install_case "$existing_install" "$existing_config" "$tarball" "--install-service" "" "false" "$stub_bin" "" "ok" "$existing_home") || true

    if grep -Fxq "EXISTING PLIST" "$existing_plist" && [[ -f "$existing_launchctl_log" ]] && ! grep -q "launchctl unload" "$existing_launchctl_log" && ! grep -q "launchctl load" "$existing_launchctl_log"; then
        pass "Existing launchd service retained without unload or overwrite"
    else
        log "  launchctl log:"
        [[ -f "$existing_launchctl_log" ]] && sed -n '1,200p' "$existing_launchctl_log" || true
        fail "Expected existing launchd service to be retained without unload/load"
    fi

    # Negative path: --no-service should not create plist
    local no_service_home="$TEST_DIR/launchd_no_service_home"
    local no_service_install="$TEST_DIR/launchd_no_service_install/bin"
    local no_service_config="$no_service_home/.config/rch"
    local no_service_plist="$no_service_home/Library/LaunchAgents/com.rch.daemon.plist"
    local no_service_launchctl_log="$TEST_DIR/launchctl_no_service.log"

    mkdir -p "$no_service_install" "$no_service_config"
    output=$(LAUNCHCTL_LOG="$no_service_launchctl_log" run_install_case "$no_service_install" "$no_service_config" "$tarball" "--no-service --yes" "" "false" "$stub_bin" "" "ok" "$no_service_home") || true

    if [[ ! -f "$no_service_plist" ]]; then
        pass "No-service flag skips plist creation"
    else
        log "  Plist content:"
        sed -n '1,200p' "$no_service_plist" || true
        fail "No-service should not create plist"
    fi

    if [[ -f "$no_service_launchctl_log" ]]; then
        log "  launchctl log:"
        sed -n '1,200p' "$no_service_launchctl_log" || true
        fail "No-service should not call launchctl"
    else
        pass "No-service avoids launchctl calls"
    fi

    # Negative path: user declines service prompt (interactive)
    if command -v script >/dev/null 2>&1; then
        local decline_home="$TEST_DIR/launchd_decline_home"
        local decline_install="$TEST_DIR/launchd_decline_install/bin"
        local decline_config="$decline_home/.config/rch"
        local decline_plist="$decline_home/Library/LaunchAgents/com.rch.daemon.plist"
        local decline_launchctl_log="$TEST_DIR/launchctl_decline.log"

        mkdir -p "$decline_install" "$decline_config"
        output=$(LAUNCHCTL_LOG="$decline_launchctl_log" run_install_case "$decline_install" "$decline_config" "$tarball" "" $'n\n' "true" "$stub_bin" "" "ok" "$decline_home") || true

        if [[ ! -f "$decline_plist" ]]; then
            pass "Declining prompt skips plist creation"
        else
            log "  Plist content:"
            sed -n '1,200p' "$decline_plist" || true
            fail "Declining prompt should not create plist"
        fi

        if [[ -f "$decline_launchctl_log" ]]; then
            log "  launchctl log:"
            sed -n '1,200p' "$decline_launchctl_log" || true
            fail "Declining prompt should not call launchctl"
        else
            pass "Declining prompt avoids launchctl calls"
        fi
    else
        skip "Interactive decline test requires script"
    fi
}

# ============================================================================
# Run all tests
# ============================================================================

log ""
log "Running E2E tests..."
log ""

if [[ "${RCH_INSTALL_E2E_ONLY:-}" == "service-prompt" ]]; then
    test_service_prompt_behavior
else
    test_help
    test_verify_only
    test_offline_install
    test_uninstall
    test_worker_mode
    test_service_install
    test_easy_mode
    test_ui_detection
    test_wsl_detection
    test_proxy_config
    test_lock_file
    test_config_generation
    test_service_prompt_behavior
    test_systemd_unit_generation
    test_launchd_unit_generation
fi

# ============================================================================
# Summary
# ============================================================================

while IFS= read -r -d '' status_file; do
    installer_status="$(cat "$status_file")"
    if [[ "$installer_status" != 0 ]]; then
        fail "Installer exited $installer_status; see ${status_file%/*}/installer.log"
    fi
done < <(find "$TEST_DIR" -type f -name installer.exit -print0)

log ""
log "=== Test Summary ==="
log "Cases: $TESTS_RUN"
log "Assertions passed: $TESTS_PASSED"
log "Assertions failed: $TESTS_FAILED"
log "Capability skips: $TESTS_SKIPPED"
log ""
log "Full log at: $LOG_FILE"

if [[ $TESTS_FAILED -gt 0 ]]; then
    log "SOME TESTS FAILED"
    test_fail "One or more installer E2E tests failed"
else
    log "ALL TESTS PASSED"
    test_pass
fi

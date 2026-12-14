#!/usr/bin/env bash
#
# run_all_e2e.sh — local and sharded CI parity runner for the e2e suite
# (remote_compilation_helper-62u24.15).
#
# Runs every scripts/e2e_*.sh with the SAME env and artifact layout CI uses, so
# an operator can reproduce a CI e2e failure locally. CI invokes this script
# (sharded across parallel runners, with optional --filter) so there is one
# code path for running an e2e, local or remote.
#
# Artifact layout (one set per script, in --out):
#   e2e_<slug>.jsonl       structured JSONL log (via RCH_E2E_LOG)
#   e2e_<slug>.build.log   combined stdout+stderr
#   e2e_<slug>.status      one JSON line: {script, os, exit_code, status, duration_ms}
#   e2e_<slug>.<name>.jsonl any target/test-logs JSONL the script emitted
#
# PASS/FAIL is the script's EXIT CODE — the authoritative signal CI gates on:
#   0            -> pass
#   4            -> skip   (E2E_SKIP_EXIT; capability/surface not present yet)
#   anything else -> fail
#
# Usage:
#   scripts/run_all_e2e.sh [--filter=<glob[,glob...]>] [--shard=<K>/<N>] [--jobs=<J>] [--out=<dir>] [--list]
#
# Options:
#   --filter=<list>  Only run scripts whose basename matches at least one comma-separated
#                    glob (default '*'), e.g. 'e2e_api_*.sh' or 'e2e_foo.sh,e2e_bar.sh'.
#   --shard=<K>/<N>  Deterministic 1-based modulo shard partition (1 <= K <= N).
#   --jobs=<J>       Max concurrent scripts inside this invocation (default 1).
#   --out=<dir>      Artifact output directory (default target/e2e-artifacts).
#   --list           Print the selected scripts (after --filter and --shard), then exit.
#   --help           Show this help.
#
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
export PROJECT_ROOT

# shellcheck disable=SC1091
source "$SCRIPT_DIR/lib/e2e_common.sh"

FILTER='*'
OUT_DIR="$PROJECT_ROOT/target/e2e-artifacts"
LIST_ONLY=0
SHARD_INDEX=1
SHARD_TOTAL=1
JOBS=1

for arg in "$@"; do
    case "$arg" in
        --filter=*) FILTER="${arg#*=}" ;;
        --out=*)    OUT_DIR="${arg#*=}" ;;
        --shard=*)
            shard_spec="${arg#*=}"
            if [[ ! "$shard_spec" =~ ^([1-9][0-9]*)/([1-9][0-9]*)$ ]]; then
                echo "run_all_e2e: invalid --shard='$shard_spec' (expected K/N with 1 <= K <= N)" >&2
                exit 2
            fi
            SHARD_INDEX="${BASH_REMATCH[1]}"
            SHARD_TOTAL="${BASH_REMATCH[2]}"
            if (( SHARD_INDEX > SHARD_TOTAL )); then
                echo "run_all_e2e: shard index $SHARD_INDEX exceeds total $SHARD_TOTAL" >&2
                exit 2
            fi
            ;;
        --jobs=*)
            jobs_spec="${arg#*=}"
            if [[ ! "$jobs_spec" =~ ^[1-9][0-9]*$ ]]; then
                echo "run_all_e2e: invalid --jobs='$jobs_spec' (expected positive integer)" >&2
                exit 2
            fi
            JOBS="$jobs_spec"
            ;;
        --list)     LIST_ONLY=1 ;;
        --help|-h)
            sed -n '2,36p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *)
            echo "run_all_e2e: unknown argument: $arg" >&2
            exit 2
            ;;
    esac
done

OS_LABEL="$(printf '%s' "${RUNNER_OS:-$(uname -s)}" | tr '[:upper:]' '[:lower:]')"
TEST_LOGS_DIR="$PROJECT_ROOT/target/test-logs"

# Bash expands the glob in sorted order. Avoid GNU find's -printf and mapfile
# so discovery also works with the system tools on macOS.
ALL_SCRIPTS=()
for script in "$PROJECT_ROOT"/scripts/e2e_*.sh; do
    [[ -f "$script" ]] || continue
    base="${script##*/}"
    # e2e_test.sh is the master tests/e2e/ orchestrator invoked by cargo-harness,
    # not a standalone scenario shard item.
    [[ "$base" == "e2e_test.sh" ]] && continue
    ALL_SCRIPTS+=("$base")
done

IFS=',' read -r -a FILTER_PATTERNS <<< "$FILTER"
FILTERED=()
for s in "${ALL_SCRIPTS[@]}"; do
    for pat in "${FILTER_PATTERNS[@]}"; do
        [[ -n "$pat" ]] || continue
        # shellcheck disable=SC2053
        if [[ "$s" == $pat ]]; then
            FILTERED+=("$s")
            break
        fi
    done
done

if [[ ${#FILTERED[@]} -eq 0 ]]; then
    echo "run_all_e2e: no e2e scripts match filter '$FILTER'" >&2
    exit 2
fi

# Empirical duration weights (seconds) from full Linux + macOS CI telemetry so
# Longest-Processing-Time (LPT) shard assignment balances heavy Cargo-compiling
# scenarios evenly across shards while remaining 100% deterministic and disjoint.
e2e_estimated_weight_s() {
    case "$1" in
        e2e_bd-1yt6.sh)              echo 360 ;;
        e2e_api_error_codes.sh)      echo 310 ;;
        e2e_api_envelope.sh)         echo 300 ;;
        e2e_bd-x1ek.sh)              echo 150 ;;
        e2e_bd-2m7j.sh)              echo 95 ;;
        e2e_bd-ceewf.sh)             echo 75 ;;
        e2e_bd-zked.sh)              echo 65 ;;
        e2e_error_experience.sh)     echo 45 ;;
        e2e_install_test.sh)         echo 35 ;;
        e2e_ui_foundation.sh)        echo 30 ;;
        e2e_fleet_reconciliation.sh) echo 24 ;;
        e2e_discovery_surfaces.sh)   echo 20 ;;
        e2e_placement_controls.sh)   echo 20 ;;
        e2e_remediation_views.sh)    echo 20 ;;
        e2e_bd-224d.sh)              echo 18 ;;
        e2e_bd-d255.sh)              echo 17 ;;
        e2e_bd-zbtgb.sh)             echo 12 ;;
        *)                           echo 5 ;;
    esac
}

SELECTED=()
if (( SHARD_TOTAL == 1 )); then
    SELECTED=("${FILTERED[@]}")
else
    shard_loads=()
    k=1
    while (( k <= SHARD_TOTAL )); do
        shard_loads[k]=0
        k=$(( k + 1 ))
    done

    while IFS=$'\t' read -r inv_weight script_name; do
        [[ -n "$script_name" ]] || continue
        weight=$(( 999999 - 10#$inv_weight ))
        best_k=1
        best_load="${shard_loads[1]}"
        k=2
        while (( k <= SHARD_TOTAL )); do
            cand_load="${shard_loads[k]}"
            if (( cand_load < best_load )); then
                best_k="$k"
                best_load="$cand_load"
            fi
            k=$(( k + 1 ))
        done
        shard_loads[best_k]=$(( best_load + weight ))
        if (( best_k == SHARD_INDEX )); then
            SELECTED+=("$script_name")
        fi
    done < <(
        for s in "${FILTERED[@]}"; do
            w="$(e2e_estimated_weight_s "$s")"
            printf '%06d\t%s\n' "$(( 999999 - w ))" "$s"
        done | LC_ALL=C sort
    )
fi

if [[ "$LIST_ONLY" -eq 1 ]]; then
    if [[ ${#SELECTED[@]} -gt 0 ]]; then
        printf '%s\n' "${SELECTED[@]}"
    fi
    exit 0
fi

mkdir -p "$OUT_DIR" "$TEST_LOGS_DIR"

if [[ ${#SELECTED[@]} -eq 0 ]]; then
    e2e_log "shard ${SHARD_INDEX}/${SHARD_TOTAL} has 0 assigned scripts for filter '${FILTER}'"
    exit 0
fi

# JSON string escaper (small, dependency-free).
json_str() {
    local s="$1"
    s="${s//\\/\\\\}"
    s="${s//\"/\\\"}"
    printf '%s' "$s"
}

run_one_script() {
    local script="$1"
    local slug="${script%.sh}"
    local log_jsonl="$OUT_DIR/${slug}.jsonl"
    local build_log="$OUT_DIR/${slug}.build.log"
    local status_file="$OUT_DIR/${slug}.status"
    local isolated_logs="$OUT_DIR/${slug}.test-logs"
    mkdir -p "$isolated_logs"

    e2e_log "running ${script} (os=${OS_LABEL}, shard=${SHARD_INDEX}/${SHARD_TOTAL})"

    local marker=""
    if (( JOBS == 1 )); then
        marker="$(mktemp)"
    fi

    local start_ms end_ms duration_ms exit_code status
    start_ms="$(e2e_now_ms)"
    set +e
    (
        cd "$PROJECT_ROOT"
        unset E2E_FILTER
        RCH_E2E_LOG="$log_jsonl" RCH_E2E_VERBOSE="${RCH_E2E_VERBOSE:-0}" \
            RCH_TEST_LOGS_DIR="$isolated_logs" \
            E2E_LOG_DIR="${E2E_LOG_DIR:-$OUT_DIR/${slug}.cases}" \
            bash "scripts/${script}"
    ) >"$build_log" 2>&1
    exit_code=$?
    set -e
    end_ms="$(e2e_now_ms)"
    duration_ms=$(( end_ms - start_ms ))

    # Collect per-script isolated JSONL logs first.
    while IFS= read -r -d '' produced; do
        cp -f "$produced" "$OUT_DIR/${slug}.$(basename "$produced")" 2>/dev/null || true
    done < <(find "$isolated_logs" -name '*.jsonl' -print0 2>/dev/null)
    rm -rf "$isolated_logs"

    # In serial mode, also sweep shared target/test-logs by timestamp marker;
    # in parallel mode, match slug-prefixed shared logs so workers never collide.
    if [[ -d "$TEST_LOGS_DIR" ]]; then
        if [[ -n "$marker" ]]; then
            while IFS= read -r -d '' produced; do
                cp -f "$produced" "$OUT_DIR/${slug}.$(basename "$produced")" 2>/dev/null || true
            done < <(find "$TEST_LOGS_DIR" -name '*.jsonl' -newer "$marker" -print0 2>/dev/null)
            rm -f "$marker"
        else
            while IFS= read -r -d '' produced; do
                cp -f "$produced" "$OUT_DIR/${slug}.$(basename "$produced")" 2>/dev/null || true
            done < <(find "$TEST_LOGS_DIR" -name "${slug}*.jsonl" -print0 2>/dev/null)
        fi
    fi

    case "$exit_code" in
        0) status="pass" ;;
        "$E2E_SKIP_EXIT") status="skip" ;;
        *) status="fail" ;;
    esac

    printf '{"script":"%s","os":"%s","exit_code":%d,"status":"%s","duration_ms":%d}\n' \
        "$(json_str "$script")" "$(json_str "$OS_LABEL")" "$exit_code" "$status" "$duration_ms" \
        >"$status_file"

    e2e_log "  -> ${script}: ${status} (exit=${exit_code}, ${duration_ms}ms)"
}

if (( JOBS == 1 )); then
    for script in "${SELECTED[@]}"; do
        run_one_script "$script"
    done
else
    active_pids=()
    for script in "${SELECTED[@]}"; do
        run_one_script "$script" &
        active_pids+=("$!")
        if (( ${#active_pids[@]} >= JOBS )); then
            wait "${active_pids[0]}" || true
            active_pids=("${active_pids[@]:1}")
        fi
    done
    for pid in "${active_pids[@]}"; do
        wait "$pid" || true
    done
fi

fail_count=0
pass_count=0
skip_count=0
for script in "${SELECTED[@]}"; do
    slug="${script%.sh}"
    status_file="$OUT_DIR/${slug}.status"
    if [[ ! -f "$status_file" ]]; then
        fail_count=$(( fail_count + 1 ))
        continue
    fi
    if grep -q '"status":"pass"' "$status_file"; then
        pass_count=$(( pass_count + 1 ))
    elif grep -q '"status":"skip"' "$status_file"; then
        skip_count=$(( skip_count + 1 ))
    else
        fail_count=$(( fail_count + 1 ))
    fi
done

echo
e2e_log "summary (shard ${SHARD_INDEX}/${SHARD_TOTAL}): ${pass_count} pass, ${fail_count} fail, ${skip_count} skip  (artifacts: ${OUT_DIR})"

# Non-zero exit iff a script genuinely failed (skips do not fail the suite).
[[ "$fail_count" -eq 0 ]]

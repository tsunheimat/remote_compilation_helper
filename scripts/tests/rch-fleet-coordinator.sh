#!/usr/bin/env bash
# Coordinator-only integration fixture. Run on u25-agent-test, never on a controller.
# Usage: bash scripts/tests/rch-fleet-coordinator.sh scripts/rch-fleet.sh [/path/to/controller/bash]
set -euo pipefail
umask 077
export PATH=/usr/sbin:/usr/bin:/sbin:/bin LC_ALL=C
if [[ $0 != /fixture.sh ]]; then
    [[ $(hostname) == u25-agent-test && $# -ge 1 && $# -le 2 ]] || exit 64
    work=$(mktemp -d /tmp/rch-coord-run-XXXXXXXX)
    printf 'Results %s\n' "$work"
    sha256sum "$1" "${2:-/bin/bash}" "$0" >"$work/inputs"
    exec /usr/bin/bwrap --unshare-user --uid 65534 --gid 65534 --unshare-net \
        --unshare-pid --unshare-uts --hostname rch-coordinator-fixture --unshare-ipc \
        --die-with-parent --ro-bind /usr /usr --symlink usr/bin /bin --symlink usr/lib /lib \
        --symlink usr/lib64 /lib64 --proc /proc --dev /dev --tmpfs /tmp \
        --ro-bind "$(realpath "$1")" /fleet.sh --ro-bind "$(realpath "$0")" /fixture.sh \
        --ro-bind "$(realpath "${2:-/bin/bash}")" /runner --bind "$work" /out --chdir /out \
        --clearenv --setenv HOME /tmp --setenv PATH /usr/bin:/bin \
        /runner --noprofile --norc /fixture.sh suite
fi
[[ $EUID == 65534 && $PWD == /out && $(hostname) == rch-coordinator-fixture &&
   ! -e /opt/rch && ! -e /run/systemd && ! -e /root && ! -e /home ]] || exit 65

if [[ $1 == suite ]]; then
    echo "Bash $BASH_VERSION" | tee summary
    failures=0
    while read -r scenario rc switches restarts done_count releases; do
        actual=0
        timeout -k 2s 22s /runner --noprofile --norc /fixture.sh run "$scenario" \
            >"$scenario.stdout" 2>"$scenario.stderr" || actual=$?
        result=PASS
        if [[ $rc != "$actual" ]]; then result=FAIL; fi
        /usr/bin/mawk -v mode="$scenario" -v sw="$switches" -v count="$restarts" -v done="$done_count" -v rel="$releases" '
            BEGIN {
                split("agent-test code1 claude1 u26-agy1",host," ")
                split("rchd rchd-matthew rchd-claude1 rchd-agy1",unit," ")
            }
            $2=="OPEN" {active[$3]=$4; opened++}
            $2=="PING" || $2=="HANDOFF" {
                if (active[$3]!=$4 || armed[$3]) bad++
                if ($2=="HANDOFF") {if ($3!=unit[r+1] || s!=4) bad++; armed[$3]=1}
                ping[$3]++; outstanding[$3]++; total++
            }
            $2=="SWITCH" || $2=="RESTART" {
                for (u in active) {if (outstanding[u]!=1) bad++; outstanding[u]=0}
            }
            $2=="SWITCH" {if ($3!=host[++s] || length(active)!=4 || r>0) bad++}
            $2=="RESTART" {
                if ($3!=unit[++r] || active[$3]!=$4 || !armed[$3] || length(active)!=5-r || s!=4 || ready!=r-1) bad++
                if (prev) {gap=$1-prev; gaps=gaps sprintf("%.4f,",gap); if(gap<1.99) bad++}
                prev=$1
            }
            $2=="READY" {if ($3!=unit[++ready] || $3 in active) bad++}
            $2=="DONE" || $2=="RELEASE" || $2=="DROP" {
                if (active[$3]!=$4) bad++
                if ($2=="DONE" && $3!=unit[++d]) bad++
                if ($2=="RELEASE") released++
                delete active[$3]
            }
            $2=="EOF" || $2=="BAD" {bad++}
            END {
                if (mode=="success") for (i=1;i<=4;i++) if (ping[unit[i]]!=4+i) bad++
                printf "locks=%d ping=%d switched=%d restart=%d done=%d ready=%d release=%d left=%d gaps=%s violations=%d\n",
                    opened,total,s,r,d,ready,released,length(active),gaps,bad
                exit (s+0!=sw || r+0!=count || d+0!=done || released+0!=rel || length(active)!=0 || bad ||
                    (mode=="success" && (opened!=4 || ready!=4 || total!=26)))
            }' "$scenario.events" >"$scenario.metrics" || result=FAIL
        printf '%s %s rc=%s expected=%s %s\n' "$result" "$scenario" "$actual" "$rc" "$(<"$scenario.metrics")" | tee -a summary
        if [[ $result == FAIL ]]; then failures=$((failures+1)); fi
    done <<'CASES'
busy 1 0 0 0 3
lock_fail 1 0 0 0 2
lost_channel 1 1 0 0 3
switch_fail 31 2 0 0 4
conditional 31 2 0 0 4
term 130 1 0 0 4
handoff_refused 1 4 0 0 3
restart_fail 32 4 2 1 3
handover_fail 1 4 1 1 3
ready_fail 33 4 1 1 3
success 0 4 4 4 0
CASES
    exit "$failures"
fi
[[ $1 == run ]] || exit 66
scenario=$2
# No genuine transport, privilege escalation, systemd or main(). This namespace
# has only fixture input, /usr, and a fresh writable output directory.
ssh() { exit 97; }
sudo() { exit 97; }
systemctl() { exit 97; }
readonly -f ssh sudo systemctl
source /fleet.sh
unset -f remote
coord=$BASHPID
event() { printf '%s %s %s %s\n' "$EPOCHREALTIME" "$1" "$2" "$3" >>"$scenario.events"; }
remote() {
    local host=$1 operation=$2 unit=$3 line n=0
    case "$operation" in
        lock_service)
            [[ $4 == "${pids[$unit]}" && $5 == "${wanted[fleet-lease]}" ]] || exit 92
            if [[ $scenario == lock_fail && $unit == rchd-claude1 ]]; then exit 20; fi
            printf 'OWNER %s\n' "$BASHPID"
            if [[ $scenario == busy && $unit == rchd-agy1 ]]; then exit 21; fi
            event OPEN "$unit" "$BASHPID"
            printf 'READY\n'
            while IFS= read -r line; do
                event "$line" "$unit" "$BASHPID"
                case "$line" in
                    PING|HANDOFF)
                        n=$((n+1))
                        if [[ $scenario == handoff_refused && $line == HANDOFF ]]; then
                            event DROP "$unit" "$BASHPID"; exit 24
                        fi
                        if [[ $scenario == lost_channel && $unit == rchd-matthew && $n == 2 ]]; then
                            event DROP "$unit" "$BASHPID"; exit 22
                        fi
                        printf 'READY\n' ;;
                    DONE)
                        if [[ $scenario == handover_fail && $unit == rchd ]]; then exit 23; fi
                        return 0 ;;
                    RELEASE) return 0 ;;
                    *) event BAD "$unit" "$BASHPID"; exit 93 ;;
                esac
            done
            event EOF "$unit" "$BASHPID"
            return 94 ;;
        switch_release)
            [[ $BASHPID == "$coord" && $3 == "${live[$host]}" && $4 == "$target" ]] || exit 94
            event SWITCH "$host" "$BASHPID"
            if [[ ( $scenario == switch_fail || $scenario == conditional ) && $host == code1 ]]; then return 31; fi
            if [[ $scenario == term && $host == agent-test ]]; then kill -TERM "$coord"; fi ;;
        restart_service)
            [[ $4 == "${pids[$unit]}" && $5 == "$target" && $6 == "${owner[$unit]}" ]] || exit 95
            event RESTART "$unit" "$6"
            if [[ $scenario == restart_fail && $unit == rchd-matthew ]]; then return 32; fi ;;
        ready)
            [[ $4 == "${pids[$unit]}" && $5 == "$target" ]] || exit 96
            if [[ $scenario == ready_fail && $unit == rchd ]]; then return 33; fi
            event READY "$unit" "$BASHPID" ;;
        *) exit 97 ;;
    esac
}
readonly -f remote
target=fixture-next
wanted[fleet-lease]=fixture-lease
pids=([rchd]=100 [rchd-matthew]=101 [rchd-claude1]=102 [rchd-agy1]=103)
for h in "${hosts[@]}"; do live[$h]=fixture-old; done
# Bash suppresses errexit inside conditions. Confirm a failed switch still stops the rollout.
if [[ $scenario == conditional ]]; then
    if activate; then exit 98; else exit 99; fi
fi
activate

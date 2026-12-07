set -eu
# Probe the platform once. The internal marker pins the minimal GNU fallback
# rather than recursively selecting a backend; it grants no lock rights.
portable=no
gnu_cancellable=no
if [ "${1-}" = --rch-gnu-holder ]; then
    shift
else
    platform=$(uname -s)
    case "$platform" in
        Darwin) portable=yes ;;
        Linux)
            # Large closures otherwise exec flock AND sh once per lock. Reuse
            # the native single-process holder when Python is available. Keep
            # small plans on GNU: interpreter startup dominates their cost.
            # The recursive marker above pins the backend for the whole plan.
            if [ "${1-0}" -ge 32 ] && PATH="${PATH-}${HOME:+:$HOME/.local/bin:$HOME/.cargo/bin}" command -v rch-wkr >/dev/null 2>&1; then
                portable=yes
            elif command -v bash >/dev/null 2>&1; then
                gnu_cancellable=yes
            fi
            ;;
    esac
fi
remaining=$1
shift
if [ "$remaining" -eq 0 ]; then
    exec 3<&-
    ready=$1
    shift
    if [ "$#" -gt 0 ]; then
        terminal=$1
        shift
        exec sh -c "$terminal" "$terminal" "$ready" "$@"
    fi
    printf '%s\n' "$ready"
    exec cat >/dev/null
fi
if [ "$portable" = yes ]; then
    # Darwin requires this backend; Linux large closures use it to avoid the
    # per-root exec chain. Acquire native flock(2) locks in ONE process via
    # rch-wkr source-lock; exec preserves PID and every acquired FD.
    rch_lock_path="${PATH-}${HOME:+:$HOME/.local/bin:$HOME/.cargo/bin}"
    PATH="$rch_lock_path" command -v rch-wkr >/dev/null 2>&1 || {
        printf 'RCH: %s source locking requires rch-wkr on PATH; no source grant acquired\n' "$platform" >&2
        exit 73
    }
    PATH="$rch_lock_path" exec rch-wkr source-lock "$remaining" "$@"
fi
if [ "$gnu_cancellable" = yes ]; then
    # Keep the GNU backend for small plans and workers without Python, but
    # own its descriptors in ONE shell instead of blocking in an exec chain.
    # flock(1) locks the inherited open file description, so its successful
    # exit does not release the parent's descriptor. A bounded contention
    # wait lets that parent notice requester EOF without a watchdog, signals,
    # PID races or a live process per root. Never retry tool errors.
    # -p ignores BASH_ENV, imported functions and inherited shell options;
    # this bootstrap must not execute a worker's interactive startup hooks.
    exec bash --noprofile --norc -p -c '
set -eu
holder_script=$1
shift
if (( BASH_VERSINFO[0] < 4 || (BASH_VERSINFO[0] == 4 && BASH_VERSINFO[1] < 1) )); then
    # Dynamic descriptors require Bash 4.1. Older/minimal workers retain
    # their existing GNU implementation; no new prerequisite is imposed.
    exec sh -c "$holder_script" "$holder_script" --rch-gnu-holder "$@"
fi
unset holder_script
refuse() {
    printf "RCH: GNU source lock acquisition failed: %s\n" "$1" >&2
    exit 73
}
requester_open() {
    # read -t 0 only tests readiness; it consumes NO bytes, including NUL.
    # A closed descriptor is not evidence of an idle, connected requester.
    [[ -e /dev/fd/0 ]] || refuse "source lock requester descriptor is unavailable"
    if IFS= read -r -t 0; then
        refuse "source lock requester ended or sent input before readiness"
    fi
}
requester_open
count=$1
ready=$2
shift 2
saved_lc_all=${LC_ALL-}
saved_lc_set=${LC_ALL+x}
export LC_ALL=C
newline="
"
cr=$(printf "\r")
case "$count" in ""|*[!0-9]*) refuse "invalid source lock count" ;; esac
[[ ${#count} -le 8 ]] || refuse "invalid source lock count"
count=$((10#$count))
[[ "$count" -gt 0 && -n "$ready" && ${#ready} -lt 4096 &&
   "$ready" != *"$newline"* && "$ready" != *"$cr"* ]] || refuse "invalid count or ready marker"
# Bound and NUL-check the data before line-oriented shell reads (which would
# otherwise discard NUL). fd 3 is already a complete caller-owned plan, not
# the release stream. Keep the final newline and require exact record count.
# Reopen only fd 3; fd 4 and every existing authority descriptor are untouched.
if IFS= read -r -d "" -n 33554433 plan <&3; then
    refuse "source lock plan contains NUL or exceeds the byte bound"
fi
[[ ${#plan} -le 33554432 && "$plan" == *"$newline" ]] || refuse "incomplete source lock plan"
exec 3<<<"${plan%$newline}"
unset plan
declare -A seen=()
paths=()
descriptors=()
modes=()
for ((i = 0; i < count; i++)); do
    IFS= read -r record <&3 || refuse "incomplete source lock plan"
    [[ ${#record} -lt 1048576 && "$record" != *"$cr"* ]] || refuse "invalid source lock record"
    case "$record" in
        "x /"*) mode=-x ;;
        "s /"*) mode=-s ;;
        *) refuse "invalid source lock record" ;;
    esac
    lock=${record:2}
    [[ ! ${seen["$lock"]+present} ]] || refuse "duplicate source lock path"
    seen["$lock"]=1
    requester_open
    [[ ! -L "$lock" && ( ! -e "$lock" || -f "$lock" ) ]] || refuse "source lock is not a regular file"
    if ! exec {lock_fd}<>"$lock"; then
        refuse "cannot open source lock descriptor"
    fi
    [[ -f /dev/fd/"$lock_fd" && ! -L "$lock" && "$lock" -ef /dev/fd/"$lock_fd" ]] || refuse "source lock path changed during open"
    # Compare retained descriptors, not pathnames that may have moved. Distinct
    # opens of one inode can self-deadlock or alias supposedly disjoint roots.
    # Reject every mode combination, including two shared locks, before flock.
    for ((j = 0; j < i; j++)); do
        [[ ! /dev/fd/"$lock_fd" -ef /dev/fd/"${descriptors[j]}" ]] || refuse "duplicate source lock inode"
    done
    paths+=("$lock")
    descriptors+=("$lock_fd")
    modes+=("$mode")
done
if IFS= read -r extra <&3 || [[ -n "$extra" ]]; then
    refuse "source lock count does not match the plan"
fi
exec 3<&-
# Like the native backend, validate the complete plan before acquiring any
# lock, and never wait while reserving only a prefix of the source closure.
# Keep the supplied order and the existing flock inodes/modes for mixed fleets.
while :; do
    for ((i = 0; i < count; i++)); do
        requester_open
        lock=${paths[i]}
        lock_fd=${descriptors[i]}
        [[ ! -L "$lock" && -f "$lock" && "$lock" -ef /dev/fd/"$lock_fd" ]] || refuse "source lock path changed during acquisition"
        if flock "${modes[i]}" -n -E 75 "$lock_fd"; then
            :
        else
            result=$?
            [[ "$result" -eq 75 ]] || refuse "flock failed without a contention verdict"
            break
        fi
    done
    [[ "$i" -lt "$count" ]] || break
    for ((j = i - 1; j >= 0; j--)); do
        flock -u "${descriptors[j]}" || refuse "cannot release partial source closure"
    done
    requester_open
    # Wait briefly on ONLY the contested root with no prefix held. If it
    # becomes available, drop this out-of-order lock before retrying the whole
    # plan. flock supplies the wait; no sleep binary or input consumption is
    # needed on minimal workers. Only the explicit contention code may retry.
    if flock "${modes[i]}" -w 0.05 -E 75 "${descriptors[i]}"; then
        flock -u "${descriptors[i]}" || refuse "cannot release contention wait lock"
    else
        result=$?
        [[ "$result" -eq 75 ]] || refuse "flock failed without a contention verdict"
    fi
done
# Revalidate the ENTIRE set after the final wait. Replacing an earlier lock
# pathname while a later root is busy must never leave a grant on old inodes.
for ((i = 0; i < count; i++)); do
    lock=${paths[i]}
    lock_fd=${descriptors[i]}
    [[ ! -L "$lock" && -f "$lock" && "$lock" -ef /dev/fd/"$lock_fd" ]] || refuse "source lock path changed during acquisition"
done
requester_open
if [[ "$saved_lc_set" ]]; then
    export LC_ALL="$saved_lc_all"
else
    unset LC_ALL
fi
if [[ "$#" -gt 0 ]]; then
    terminal=$1
    shift
    exec sh -c "$terminal" "$terminal" "$ready" "$@"
fi
printf "%s\n" "$ready"
exec cat >/dev/null
' rch-gnu-source-holder "$0" "$remaining" "$@"
fi
IFS= read -r record <&3 || exit 73
case "$record" in
    'x /'*) mode=-x ;;
    's /'*) mode=-s ;;
    *) exit 73 ;;
esac
lock=${record#??}
exec flock "$mode" --no-fork -- "$lock" sh -c "$0" "$0" --rch-gnu-holder "$((remaining - 1))" "$@"

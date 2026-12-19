#!/usr/bin/env bash
# External Linux host maintenance. No automatic updates, installation hooks or service.
# See docs/runbooks/rch-fleet.md. Run as matthew on claude1, never through a build shim.
set -euo pipefail
export PATH=/usr/sbin:/usr/bin:/sbin:/bin LC_ALL=C
umask 077

fail() { printf 'rch-fleet: %s\n' "$*" >&2; exit 1; }

# One inventory for inspection, staging, switching and acceptance. Order matters.
hosts=(agent-test code1 claude1 u26-agy1)
inventory() {
    units=()
    tools=(rch rchd)
    case "$1" in
        agent-test) machine=u25-agent-test; tools=(rch-wkr) ;;
        code1)      machine=u25-code1; units=(rchd rchd-matthew); tools+=(rch-wkr) ;;
        claude1)    machine=u25-claude1; units=(rchd-claude1) ;;
        u26-agy1)   machine=u26-agy1; units=(rchd-agy1) ;;
        *) fail "unknown host $1" ;;
    esac
}

account() {
    worker=agnet-test
    remote_uid=0
    case "$1" in
        rchd)         uid=0;    socket=/run/rch/rch.sock ;;
        rchd-matthew) uid=1000; socket=/run/rch-matthew/rch.sock
                      worker=agent-test-matthew; remote_uid=1000 ;;
        rchd-claude1) uid=1000; socket=/run/rch-claude1/rch.sock ;;
        rchd-agy1)    uid=0;    socket=/run/rch-agy1/rch.sock ;;
        *) fail "unknown service $1" ;;
    esac
}

# All functions in this section execute on the selected host with a clean environment.
trusted() {
    local p
    for p in "$@"; do
        [[ ! -L $p && $(stat -c %u "$p") == 0 && $((8#$(stat -c %a "$p") & 022)) == 0 ]] ||
            fail "untrusted owner, mode or symlink at $p"
    done
}

digest() { sha256sum -- "$1" | cut -d' ' -f1; }

selector() {
    local path
    path=$(readlink /opt/rch/current)
    [[ $path =~ ^/opt/rch/releases/[0-9a-f]{40}$ ]] || fail "invalid current on $machine"
    trusted /opt/rch /opt/rch/releases "$path" "$path/bin"
    printf '%s\n' "${path##*/}"
}

check_file() {
    local file=$1 rev=$2
    trusted "$file"
    [[ -f $file && $(stat -c %a "$file") == 755 ]] || fail "expected 0755 $file"
    grep -aFq -- "$rev" "$file" || fail "missing embedded revision $rev in $file"
}

# Import only three named files from agent-test, pinned by the approved manifest.
# The destination stays private and unpublished until every copied byte matches.
bundle() {
    local rev=$1 dir=$2 pin=$3 mode=$4 dest=/opt/rch/incoming/$1
    local file name hash scratch
    [[ $machine == u25-agent-test && $rev =~ ^[0-9a-f]{40}$ && $pin =~ ^[0-9a-f]{64}$ &&
        $dir == /* && $(readlink -e -- "$dir") == "$dir" ]] || fail 'invalid release input'
    trusted /opt/rch /opt/rch/incoming "$dir" "$dir/SHA256SUMS"
    [[ -f $dir/SHA256SUMS && $(digest "$dir/SHA256SUMS") == "$pin" ]] || fail 'manifest digest mismatch'
    local -A expected=()
    while read -r hash name; do
        [[ $hash =~ ^[0-9a-f]{64}$ && $name =~ ^(rch|rchd|rch-wkr)$ ]] || fail 'unexpected checksum entry'
        [[ ! -v expected[$name] ]] || fail "duplicate checksum for $name"
        expected[$name]=$hash
    done < "$dir/SHA256SUMS"
    [[ ${#expected[@]} == 3 && $(digest "$dir/SHA256SUMS") == "$pin" ]] || fail 'invalid release manifest'
    for name in rch rchd rch-wkr; do
        file=$dir/$name
        trusted "$file"
        [[ -f $file && $(digest "$file") == "${expected[$name]}" ]] || fail "bad bundle member $name"
        grep -aFq -- "$rev" "$file" || fail "$name does not contain $rev"
    done
    if [[ -e $dest || -L $dest ]]; then
        for name in rch rchd rch-wkr; do
            [[ $(artifact "$rev" "$name" checksum) == "${expected[$name]}" ]] ||
                fail "refusing to replace existing $dest/$name"
        done
    elif [[ $mode == publish ]]; then
        scratch=$(mktemp -d /opt/rch/incoming/.release.XXXXXXXX)
        for name in rch rchd rch-wkr; do
            install -m 0755 -- "$dir/$name" "$scratch/$name"
            [[ $(digest "$scratch/$name") == "${expected[$name]}" ]] || fail "input changed during transfer"
        done
        install -m 0644 -- "$dir/SHA256SUMS" "$scratch/SHA256SUMS"
        [[ $(digest "$scratch/SHA256SUMS") == "$pin" ]] || fail 'manifest changed during transfer'
        mv -nT -- "$scratch" "$dest"
        [[ ! -e $scratch ]] || fail "concurrent publication at $dest"
    fi
    for name in rch rchd rch-wkr; do echo "$name ${expected[$name]}"; done
}

# The release on agent-test is an operator-approved input, separate from the live worker.
artifact() {
    local rev=$1 name=$2 dir=/opt/rch/incoming/$1 file expected
    [[ $machine == u25-agent-test && $rev =~ ^[0-9a-f]{40}$ ]] || fail "invalid source"
    case "$name" in
        fleet-lease)
            [[ ${4:-} =~ ^[0-9a-f]{64}$ ]] || fail 'expected the maintenance source digest'
            trusted /opt/rch/maintenance
            dir=/opt/rch/maintenance/$4 ;;
        rch|rchd|rch-wkr) trusted /opt/rch/incoming ;;
        *) fail "unknown artifact" ;;
    esac
    [[ -d $dir ]] || fail "prepare $dir on agent-test first (docs/runbooks/rch-fleet.md)"
    file=$dir/$name
    trusted /opt/rch "$dir" "$dir/SHA256SUMS" "$file"
    expected=$(awk -v n="$name" 'NF==2 && $2==n {print $1}' "$dir/SHA256SUMS")
    [[ $expected =~ ^[0-9a-f]{64}$ && -f $file && $(digest "$file") == "$expected" ]] ||
        fail "bad checksum or missing artifact $file"
    if [[ $name != fleet-lease ]]; then check_file "$file" "$rev"; fi
    if [[ $3 == stream ]]; then cat "$file"; else echo "$expected"; fi
}

# Never overwrite a retained binary. Publish only the bytes pinned during preflight.
receive() {
    local rev=$1 name=$2 hash=$3 dir=/opt/rch/releases/$1/bin dest tmp
    trusted /opt/rch /opt/rch/releases
    if [[ $name == fleet-lease ]]; then
        dir=/opt/rch/maintenance
        name=fleet-lease.$hash
    else
        [[ " ${tools[*]} " == *" $name "* ]] || fail "wrong host for $name"
        if [[ ! -e ${dir%/bin} ]]; then mkdir -m 0755 "${dir%/bin}"; fi
        trusted "${dir%/bin}"
    fi
    if [[ ! -e $dir ]]; then mkdir -m 0755 "$dir"; fi
    trusted "$dir"
    dest=$dir/$name
    if [[ -e $dest || -L $dest ]]; then
        trusted "$dest"
        [[ -f $dest && $(digest "$dest") == "$hash" ]] || fail "existing artifact differs at $dest"
        cat >/dev/null
    else
        tmp=$(mktemp "$dir/.stage.XXXXXXXX")
        cat > "$tmp"
        [[ $(digest "$tmp") == "$hash" ]] || fail "transfer failed, inspect $tmp"
        chmod 0755 "$tmp"
        mv -nT -- "$tmp" "$dest"
        [[ ! -e $tmp ]] || fail "concurrent publication of $dest"
    fi
    [[ $(digest "$dest") == "$hash" && -x $dest ]] || fail "cannot use $dest"
}

api() {
    # Read-only status paths. Lease ownership needs a persistent peer, see rch-fleet-lease.rs.
    printf 'GET /%s\n' "$1" | setpriv --reuid="$uid" --regid="$uid" --clear-groups nc -U -N -w 5 "$socket" |
        awk 'NR==1 && $2!=200 {exit 1} body {print} /^\r?$/ {body=1}' | jq -ce .
}

service() {
    local unit=$1 rev=$2 state=$3 pid peer info started
    account "$unit"
    systemctl is-active --quiet "$unit"
    pid=$(systemctl show "$unit" -p MainPID --value)
    [[ $pid =~ ^[1-9][0-9]*$ && $(stat -c '%u:%a' "$socket") == "$uid:600" ]] ||
        fail "invalid socket or PID for $unit"
    peer=$(ss -xlpnH | awk -v s="$socket" '$5==s {print}')
    [[ $peer == *"pid=$pid,"* && $(stat -c %u "/proc/$pid") == "$uid" ]] || fail "$unit peer mismatch"
    [[ $(systemctl show "$unit" -p ExecStart --value) == *'path=/opt/rch/current/bin/rchd ;'* ]] ||
        fail "$unit has a pinned ExecStart"
    if [[ $state != recovery ]]; then
        [[ /proc/$pid/exe -ef /opt/rch/releases/$rev/bin/rchd ]] || fail "$unit still runs another release"
    else
        [[ $(readlink "/proc/$pid/exe") =~ ^/opt/rch/releases/[0-9a-f]{40}/bin/rchd$ ]] ||
            fail "$unit has an unmanaged executable"
    fi
    info=$(api restart-admission)
    jq -e '.success==true and .admission_closed==false and .maintenance_closed==false and
        .shutdown_committed==false and has("maintenance_owner") and .maintenance_owner==null and
        .ownership_failed==false and has("ownership_error") and .ownership_error==null and
        has("client_lease_scan_error") and .client_lease_scan_error==null' \
        <<<"$info" >/dev/null || fail "$unit admission unavailable"
    if [[ $state != audit ]]; then
        jq -e '[.active_build_ids,.queued_build_ids,.client_lease_ids,.orphaned_build_ids] |
            all(type=="array")' <<<"$info" >/dev/null || fail "$unit incomplete admission data"
        if ! jq -e '[.active_build_ids,.queued_build_ids,.client_lease_ids,.orphaned_build_ids] |
                all(.==[])' <<<"$info" >/dev/null; then
            [[ $state == readiness ]] || fail "$unit busy"
            echo "BUSY $unit"
        fi
    fi
    info=$(api status)
    jq -e --arg worker "$worker" '.workers|length==1 and .[0].id==$worker' <<<"$info" >/dev/null ||
        fail "$unit worker mismatch"
    if [[ $state != recovery ]]; then
        jq -e '.workers[0] | .status=="healthy" and .total_slots>0 and .bypass==null' \
            <<<"$info" >/dev/null || fail "$unit worker unavailable"
    fi
    started=$(systemctl show "$unit" -p ExecMainStartTimestamp --value --timestamp=unix)
    printf 'UNIT %s %s %s %s %s\n' "$unit" "$pid" "$uid" "$worker" "${started#@}"
}

topology() {
    local active expected sockets actual unit dir
    active=$(systemctl list-units 'rchd*.service' --state=running --plain --no-legend --no-pager |
        awk '{sub(/\.service$/, "", $1); print $1}' | sort)
    expected=$(printf '%s\n' "${units[@]}" | sort)
    [[ $active == "$expected" ]] || fail "$machine unexpected running services [$active]"
    sockets=$(for unit in "${units[@]}"; do account "$unit"; echo "$socket"; done | sort)
    actual=$(find /run -mindepth 2 -maxdepth 2 -type s -path '/run/rch*/rch.sock' -print | sort)
    [[ $actual == "$sockets" ]] || fail "$machine socket roster differs"
    if [[ $machine == u25-code1 ]]; then
        for dir in rchd rch-wkr; do
            [[ $(readlink "/usr/local/bin/$dir") == "/opt/rch/current/bin/$dir" ]] ||
                fail "$machine $dir bypasses current"
        done
    elif [[ $machine == u25-claude1 || $machine == u26-agy1 ]]; then
        [[ /usr/local/libexec/remote-test-codex-hook-bootstrap -ef /opt/rch/launchers/controller ]] ||
            fail "$machine stale bootstrap"
    else
        [[ /usr/local/bin/rch-wkr -ef /opt/agent-test/current/scripts/rch-wkr ]] ||
            fail "worker storage guard missing"
        grep -Fq 'exec /opt/rch/worker/rch-wkr ' /usr/local/bin/rch-wkr
        for dir in /opt/rch/worker /usr/local/libexec/rch-code1-matthew; do
            trusted "$dir" "$dir/rch-wkr"
            grep -Fq 'exec /opt/rch/current/bin/rch-wkr ' "$dir/rch-wkr" ||
                fail "pinned worker in $dir"
        done
        for dir in /var/lib/rch-worker/matthew/{ssh-tmp,ssh-var-tmp} /srv/remote-test/work/rch-matthew; do
            [[ -d $dir && ! -L $dir && $(stat -c %u:%a "$dir") == 1000:700 ]] || fail "missing private mount $dir"
        done
    fi
}

# Inspect the managed PATH and profile registrations without sourcing user scripts.
audit_frontend() (
    set -o pipefail
    local unit=${1-} bin=${2-} user=root home=/root controller=/opt/rch/launchers/controller
    local launcher=$controller cfg rtk f required version shims account activation
    local -a hooks=() profiles=(.bashrc .profile) as_user
    frontend_error() { printf 'frontend %s failed (%s)\n' "$unit" "$*" >&2; exit 1; }
    unit=${unit%.service}
    [[ $# == 2 && $EUID == 0 && $bin =~ ^/opt/rch/releases/[0-9a-f]{40}/bin/rch$ ]] ||
        frontend_error 'expected root, unit and release executable'
    case "$unit" in
        rchd) hooks=(.codex/hooks.json .gemini/config/hooks.json); profiles+=(.zshrc) ;;
        rchd-matthew) user=matthew; launcher=/opt/rch/launchers/matthew; hooks=(.claude-cc/settings.json) ;;
        rchd-claude1)
            user=matthew; profiles+=(.zshrc)
            hooks=(.codex/hooks.json .gemini/config/hooks.json .claude{,-ds,-hermes}/settings.json) ;;
        rchd-agy1) hooks=(.gemini/config/hooks.json) ;;
        *) frontend_error 'unknown controller' ;;
    esac
    [[ $user == root ]] || home=/home/matthew
    cfg=$home/.config/rch
    [[ $unit != rchd-agy1 ]] || cfg=/etc/rch-agy1/root
    shims=$home/.rch/shims
    account=$(systemctl show "$unit.service" -p User --value) || frontend_error 'service identity'
    [[ $account == "$user" && $(readlink -e /usr/local/bin/rch) == "$controller" ]] ||
        frontend_error 'service account or CLI link'
    for f in "$bin" "$controller" "$launcher"; do
        [[ -f $f && -x $f && $(readlink -e "$f") == "$f" && $(stat -c '%u:%a' "$f") == 0:755 ]] ||
            frontend_error "untrusted executable $f"
    done
    grep -Fxq 'exec /opt/rch/current/bin/rch "$@"' "$launcher" &&
        grep -Eq '^export .*RCH_REQUIRE_REMOTE=1( |$)' "$launcher" &&
        grep -Eq '^export .*RCH_ENABLED=1( |$)' "$launcher" || frontend_error 'launcher policy'
    if [[ $unit != rchd ]]; then
        grep -Fxq "export RCH_CONFIG_DIR=$cfg" "$launcher" || frontend_error 'launcher config'
    fi
    systemctl show "$unit.service" -p Environment --value | tr ' ' '\n' |
        grep -Fx "RCH_CONFIG_DIR=$cfg" >/dev/null || frontend_error 'service config'
    cd / || frontend_error 'cwd'
    as_user=(/usr/bin/setpriv --reuid="$user" --regid="$user" --init-groups --no-new-privs
        /usr/bin/env -i HOME="$home" USER="$user" PATH=/usr/sbin:/usr/bin:/sbin:/bin
        RCH_CONFIG_DIR="$cfg" RCH_NO_UPDATE_CHECK=1)
    "${as_user[@]}" /usr/bin/awk '/^(hook_starts_daemon|daemon_installs_hooks) = false$/ {ok[$1]=1}
        END {exit (length(ok)!=2)}' "$cfg/config.toml" || frontend_error 'hook policy'
    if [[ $unit == rchd-matthew ]]; then
        grep -Fxq 'if [ "$(/usr/bin/id -u)" = 1000 ]; then exec /opt/rch/launchers/matthew "$@"; fi' "$controller" &&
            "${as_user[@]}" /usr/bin/test -x "$home/.local/bin/rch" &&
            "${as_user[@]}" /usr/bin/grep -Fxq 'exec /opt/rch/launchers/matthew "$@"' "$home/.local/bin/rch" ||
            frontend_error 'user launcher'
    fi
    rtk=$home/.local/bin/rtk
    [[ $unit != rchd-matthew ]] || rtk=$home/.local/lib/claude-startup/bin/rtk
    if [[ $unit != rchd-agy1 ]]; then
        "${as_user[@]}" /usr/bin/test -x "$rtk" && "${as_user[@]}" /usr/bin/test -x "${rtk%/*}/.rtk.rch-real" &&
            "${as_user[@]}" /usr/bin/grep -q '^# rch-user-tool-wrap-version:' "$rtk" &&
            grep -Fq "RCH_SHIM_REAL_TOOL=\"${rtk%/*}/.rtk.rch-real\"" "$launcher" || frontend_error 'RTK'
    fi
    for f in "${profiles[@]}"; do
        "${as_user[@]}" /usr/bin/awk -v bashrc="$f" '
            /^[ \t]*[.] "[$]HOME\/[.]rch\/controller-env[.]sh"$/ {at=NR; if(!early) early=NR}
            /^[^#]*return/ && !ret {ret=NR}
            END {exit !(at && at==NR-1 && (bashrc!=".bashrc" || (early<ret && ret<at)))}' "$home/$f" ||
            frontend_error "$f"
    done
    activation='. "$HOME/.rch/env"'
    [[ $unit != rchd ]] || activation='PATH="$HOME/.rch/shims${_rch_entry_have:+:$_rch_entry_join}"'
    "${as_user[@]}" /usr/bin/grep -Fxq "$activation" "$home/.rch/controller-env.sh" &&
        "${as_user[@]}" /usr/bin/grep -Fq 'export BASH_ENV="$HOME/.rch/controller-env.sh"' "$home/.rch/controller-env.sh" &&
        "${as_user[@]}" /usr/bin/grep -Fq '_rch_shim_dir="$HOME/.rch/shims"' "$home/.rch/env" || frontend_error 'activation'
    for f in "${hooks[@]}"; do
        required=
        case "$f" in
            .claude-cc/*) required="${rtk%/*}/.rtk.rch-real hook claude" ;;
            .claude/*|.claude-hermes/*) required='rtk hook claude' ;;
        esac
        "${as_user[@]}" /usr/bin/jq -e --arg keep "$required" '
            type=="object" and (has("rch")|not) and
            ([.. | objects | .PreToolUse? // empty | .[] | .hooks[] | .command // ""] |
             all(.[]; test("(^|[ /])(rch(-controller|-tool-hook[.]py|-hook[.]py)?|remote-test-codex-hook-bootstrap)( |$)")|not)
             and ($keep=="" or index($keep)!=null))' "$home/$f" >/dev/null || frontend_error "$f"
    done
    # Only the trusted release runs. pgrep is the subprocess used by shim status.
    [[ ! -e $shims/pgrep && ! -L $shims/pgrep ]] || frontend_error 'shadowed pgrep'
    version=$("${as_user[@]}" /usr/bin/env PATH="$shims:/usr/sbin:/usr/bin:/sbin:/bin" "$bin" --json shim status |
        /usr/bin/jq -er --arg unit "$unit" --arg dir "$shims" '
            [.generic_tools[].tool] as $tools |
            select(.installed and .clippy_shim_installed and .version==.embedded_version and .routing.ready
                and ($tools|length)==20 and ($tools|unique|length)==20
                and all(.generic_tools[]; .installed and .up_to_date and .on_path_ahead)
                and ([.routing.tools[].tool]|sort)==(($tools+["cargo","cargo-clippy"])|sort)
                and all(.routing.tools[]; .installed and .executable and .intercepted and
                    .shim==($dir+"/"+.tool) and .resolved_path==.shim)
                and (.up_to_date or ($unit=="rchd-claude1" and .toolchains_wrapped==0 and .toolchains_total>0))
                and ($unit!="rchd" or .toolchains_wrapped>=4)) | .embedded_version') || frontend_error 'shim status'
    for f in cargo cargo-clippy; do
        "${as_user[@]}" /usr/bin/grep -Fxq "# rch-shim-version: $version" "$shims/$f" || frontend_error "$f"
    done
    printf 'frontend %s %s managed PATH 20+2, Cargo %s, %d hook files OK\n' "$unit" "$user" "$version" "${#hooks[@]}" >&2
)

inspect() {
    local state=$1 rev file tool unit
    rev=$(selector)
    echo "LIVE $machine $rev"
    topology
    for tool in "${tools[@]}"; do
        file=/opt/rch/releases/$rev/bin/$tool
        check_file "$file" "$rev"
        printf 'HASH %s ' "$tool"
        digest "$file"
    done
    for unit in "${units[@]}"; do
        service "$unit" "$rev" "$state"
        if [[ $state != recovery ]]; then audit_frontend "$unit" "/opt/rch/releases/$rev/bin/rch"; fi
    done
}

candidate() {
    local rev=$1 dir=/opt/rch/releases/$1/bin file tool unit
    trusted /opt/rch /opt/rch/releases "${dir%/bin}" "$dir"
    for tool in "${tools[@]}"; do
        file=$dir/$tool
        check_file "$file" "$rev"
        RCH_NO_UPDATE_CHECK=1 "$file" --version | grep -F -- "${rev:0:12}" >&2
        printf 'HASH %s ' "$tool"
        digest "$file"
    done
    if [[ $machine == u25-agent-test ]]; then
        setpriv --reuid=1000 --regid=1000 --clear-groups /usr/bin/test -x "$dir/rch-wkr"
    fi
    for unit in "${units[@]}"; do
        audit_frontend "$unit" "$dir/rch"
    done
}

lock_service() {
    local unit=$1 pid=$2 file=/opt/rch/maintenance/fleet-lease.$3
    account "$unit"
    trusted /opt/rch/maintenance "$file"
    [[ $(digest "$file") == "$3" && $(systemctl show "$unit" -p MainPID --value) == "$pid" ]] ||
        fail "$unit changed before admission"
    echo "OWNER $BASHPID"
    exec "$file" "$socket" "$pid"
}

switch_release() {
    local expected=$1 target=$2 link
    [[ $(selector) == "$expected" ]] || fail "$machine changed before activation"
    if [[ $expected != "$target" ]]; then
        link=/opt/rch/.current.$(< /proc/sys/kernel/random/uuid)
        ln -s "/opt/rch/releases/$target" "$link"
        mv -Tf "$link" /opt/rch/current
    fi
    [[ $(selector) == "$target" ]] || fail "$machine switch failed"
}

restart_service() {
    local unit=$1 pid=$2 target=$3
    [[ $(selector) == "$target" && $(systemctl show "$unit" -p MainPID --value) == "$pid" ]] ||
        fail "$unit changed before restart"
    account "$unit"
    # The owning process on the other SSH channel renews throughout the switch.
    api restart-admission | jq -e --argjson owner "$4" '
        .success and .restart_permitted and .admission_closed and .maintenance_closed and
        .maintenance_owner.pid==$owner and .maintenance_owner.purpose=="restart" and
        .maintenance_owner.owner_presence=="live" and .orphaned_build_ids==[] and
        .ownership_failed==false' >/dev/null
    systemctl restart "$unit"
}

ready() {
    local unit=$1 pid=$2 target=$3 new i
    account "$unit"
    for ((i=0; i<30; i++)); do
        new=$(systemctl show "$unit" -p MainPID --value)
        if [[ $new != "$pid" && /proc/$new/exe -ef /opt/rch/releases/$target/bin/rchd && -S $socket ]] &&
            systemctl is-active --quiet "$unit" &&
            api restart-admission | jq -e '.success and .admission_closed==false and
                .ownership_failed==false and .client_lease_scan_error==null' >/dev/null; then
            echo "STARTED $machine $unit pid=$new" >&2
            return 0
        fi
        sleep 1
    done
    fail "$unit did not reopen on $target"
}

wait_for_workers() {
    local unit i
    for unit in "${units[@]}"; do
        account "$unit"
        for ((i=0; i<60; i++)); do
            if api status | jq -e --arg worker "$worker" '.workers | length == 1 and
                .[0].id==$worker and .[0].status=="healthy" and .[0].total_slots>0 and
                .[0].bypass==null' >/dev/null; then break; fi
            sleep 2
        done
        (( i < 60 )) || fail "$unit awaiting worker recovery, check admission and retry verify later"
    done
}

smoke() {
    local unit=$1 rev=$2 user=root
    account "$unit"
    if [[ $uid == 1000 ]]; then user=matthew; fi
    # A real, remote-only identity probe. Retain each receipt under the controller UID.
    runuser -u "$user" -- env -i HOME="$(getent passwd "$user" | cut -d: -f6)" \
        USER="$user" LOGNAME="$user" PATH=/usr/local/bin:/usr/bin:/bin RCH_NO_UPDATE_CHECK=1 \
        /bin/bash --noprofile --norc -euc '
            umask 077
            cd /mnt/vibe-coding-share/develop/remote_compilation_helper
            out=$(mktemp -d "$HOME/.rch/accept.XXXXXXXX")
            echo "RECEIPT $USER $out/result.json"
            /usr/local/bin/rch exec --no-self-healing --no-hook-auto-start --job --workspace shared \
                --require-remote --worker "$1" --timeout 90s --cwd "$PWD" --json-result "$out/result.json" \
                -- sh -ec "$4" "verify-$5" "$2" "$3" </dev/null
            jq -e --arg worker "$1" "$6" "$out/result.json" >/dev/null
        ' sh "$worker" "$remote_uid" "$rev" \
        'hostname; id -u; pwd; test "$(hostname)" = u25-agent-test
         test "$(id -u)" = "$1"
         test "$(readlink -e /opt/rch/current)" = "/opt/rch/releases/$2"
         test "$PWD" = /mnt/vibe-coding-share/develop/remote_compilation_helper' "$unit" \
        '.location=="remote" and .worker_id==$worker and .outcome=="completed" and .remote_exit_code==0'
}

# Coordinator on claude1. Only pass fixed function names and quoted arguments.
remote() {
    local host=$1 defs args cmd
    shift
    defs=$(declare -f fail inventory account trusted digest selector check_file bundle artifact receive \
        api service topology audit_frontend inspect candidate lock_service switch_release restart_service ready wait_for_workers smoke)
    printf -v args '%q ' "$@"
    cmd="set -euo pipefail; shopt -s inherit_errexit; umask 022
$defs
inventory $host
[[ \$(hostname) == \"\$machine\" && \$EUID == 0 ]] || fail 'host or account mismatch'
cd /
$args"
    local -a clean=(/usr/bin/env -i PATH="$PATH" LC_ALL=C HOME=/root /bin/bash --noprofile --norc -c "$cmd")
    if [[ $host == claude1 ]]; then
        sudo -n -- "${clean[@]}"
    else
        printf -v cmd '%q ' "${clean[@]}"
        ssh -T -o BatchMode=yes -o ConnectTimeout=10 -o StrictHostKeyChecking=yes \
            -o ServerAliveInterval=10 -o ServerAliveCountMax=2 "$host" "$cmd"
    fi
}

declare -A live=() pids=() sums=() wanted=() owner=() readers=() writers=() children=()
declare -A starts=()
busy=()
collect() {
    local state=$1 host rows tag a b c d e
    live=(); pids=(); sums=(); starts=(); busy=()
    for host in "${hosts[@]}"; do
        inventory "$host"
        rows=$(remote "$host" inspect "$state" </dev/null)
        printf '%s\n' "$rows"
        while read -r tag a b c d e; do
            case "$tag" in
                LIVE)
                    [[ $a == "$machine" && $b =~ ^[0-9a-f]{40}$ ]] || fail "bad identity $host"
                    live[$host]=$b
                    if [[ $state != recovery && $b != "${live[agent-test]}" ]]; then fail "$host revision drift"; fi ;;
                HASH)
                    [[ $b =~ ^[0-9a-f]{64}$ ]] || fail "$host bad digest"
                    if [[ $state != recovery && ${sums[$a]:-$b} != "$b" ]]; then fail "$host $a differs"; fi
                    sums[$a]=$b ;;
                BUSY)
                    [[ $state == readiness ]] || fail "busy service $a"
                    busy+=("$a") ;;
                UNIT)
                    [[ $b =~ ^[1-9][0-9]*$ && $e =~ ^[1-9][0-9]*$ ]] || fail "bad unit $host"
                    if [[ $state != recovery && -n ${starts[$e]-} ]]; then fail "same-second start $a and ${starts[$e]}"; fi
                    starts[$e]=$a; pids[$a]=$b ;;
                *) fail "unexpected output from $host" ;;
            esac
        done <<<"$rows"
        [[ -n ${live[$host]-} ]] || fail "missing host $host"
    done
    [[ ${#pids[@]} == 4 && ${#sums[@]} == 3 ]] || fail 'incomplete inventory'
}

# Require the same retained bytes on every target before rollback. A new release
# additionally has to match the manifest read from the trusted worker at plan time.
validate_release() {
    local host rows tag name sha
    for host in "${hosts[@]}"; do
        rows=$(remote "$host" candidate "$target" </dev/null)
        while read -r tag name sha; do
            [[ $tag == HASH && $sha =~ ^[0-9a-f]{64}$ && ${wanted[$name]:-$sha} == "$sha" ]] ||
                fail "inconsistent candidate on $host"
            wanted[$name]=$sha
        done <<<"$rows"
    done
    [[ -n ${wanted[rch]-} && -n ${wanted[rchd]-} && -n ${wanted[rch-wkr]-} ]] || fail 'incomplete release'
}

transfer() {
    remote agent-test artifact "$target" "$2" stream "$lease_source" </dev/null |
        remote "$1" receive "$target" "$2" "${wanted[$2]}"
}

expect_ready() {
    local line
    read -r -t 15 -u "${readers[$1]}" line && [[ $line == READY ]] || fail "lease lost for $1"
}

hold_service() {
    local host=$1 unit=$2 fd_in fd_out tag id src dest
    # Keep the SSH channel open so that every renewal has the same kernel peer.
    coproc { remote "$host" lock_service "$unit" "${pids[$unit]}" "${wanted[fleet-lease]}"; }
    children[$unit]=$COPROC_PID
    src=${COPROC[0]}; dest=${COPROC[1]}
    exec {fd_in}<&"$src" {fd_out}>&"$dest"
    exec {src}<&- {dest}>&-
    readers[$unit]=$fd_in; writers[$unit]=$fd_out
    unset COPROC COPROC_PID
    read -r -t 15 -u "$fd_in" tag id && [[ $tag == OWNER && $id =~ ^[1-9][0-9]*$ ]] ||
        fail "cannot confirm lease owner for $unit"
    owner[$unit]=$id
    expect_ready "$unit"
}

renew_all() {
    local u next=${1:-} request
    for u in "${!writers[@]}"; do
        request=PING
        if [[ $u == "$next" ]]; then request=HANDOFF; fi
        printf '%s\n' "$request" >&"${writers[$u]}" || fail "disconnected from $u"
        expect_ready "$u"
    done
}

finish_lease() {
    local unit=$1 fd_in=${readers[$1]} fd_out=${writers[$1]} rc=0
    printf '%s\n' "$2" >&"$fd_out" || rc=1
    exec {fd_out}>&- {fd_in}<&-
    unset 'readers[$unit]' 'writers[$unit]'
    wait "${children[$unit]}" || rc=1
    return "$rc"
}

on_exit() {
    local rc=$? unit
    trap - EXIT INT TERM HUP
    # Free the other daemons even if an SSH channel takes time to exit.
    for unit in "${!writers[@]}"; do
        printf 'RELEASE\n' >&"${writers[$unit]}" || echo "Lost channel to $unit" >&2
    done
    for unit in "${!writers[@]}"; do
        wait "${children[$unit]}" || echo "Check admission on $unit before continuing" >&2
    done
    if ((rc)); then
        echo 'Fleet change incomplete. Inspect selectors, running services and admissions before retry or rollback.' >&2
    fi
    exit "$rc"
}

activate() {
    local host unit
    trap on_exit EXIT
    trap 'exit 130' INT TERM HUP
    trap '' PIPE
    for host in "${hosts[@]}"; do
        inventory "$host"
        for unit in "${units[@]}"; do hold_service "$host" "$unit"; done
    done
    [[ ${#writers[@]} == 4 ]] || fail 'missing maintenance owner'
    for host in "${hosts[@]}"; do
        renew_all
        remote "$host" switch_release "${live[$host]}" "$target" </dev/null || exit "$?"
        echo "SELECTED $host $target"
    done
    for host in "${hosts[@]}"; do
        inventory "$host"
        for unit in "${units[@]}"; do
            renew_all "$unit"
            remote "$host" restart_service "$unit" "${pids[$unit]}" "$target" "${owner[$unit]}" </dev/null || exit "$?"
            finish_lease "$unit" DONE || fail "unconfirmed handover for $unit"
            remote "$host" ready "$unit" "${pids[$unit]}" "$target" </dev/null || exit "$?"
            # The high bits of the remote build ID are derived from the startup second.
            sleep 2
        done
    done
}

verify_live() {
    local host unit name
    [[ ${live[agent-test]} == "$target" ]] || fail 'wrong active revision'
    for name in rch rchd rch-wkr; do
        [[ ${sums[$name]} == "${wanted[$name]}" ]] || fail "unexpected live $name"
    done
    for host in "${hosts[@]}"; do
        inventory "$host"
        for unit in "${units[@]}"; do remote "$host" smoke "$unit" "$target" </dev/null; done
    done
}

usage() {
    cat <<'USAGE'
Usage on claude1 as matthew
  bash scripts/rch-fleet.sh audit [FULL_COMMIT]
  bash scripts/rch-fleet.sh ready
  bash scripts/rch-fleet.sh deploy FULL_COMMIT [--from AGENT_TEST_DIR MANIFEST_SHA256] [--apply]
  bash scripts/rch-fleet.sh rollback FULL_COMMIT [--apply]
  bash scripts/rch-fleet.sh verify FULL_COMMIT --apply
Without --apply all operations are read-only. verify submits four remote identity jobs.
See docs/runbooks/rch-fleet.md for artifacts, authorization and interrupted rollouts.
USAGE
}

main() {
    local action=${1:-audit} apply=${3:-} state=preflight host name
    local from= pin= rows hash
    target=${2:-}
    if [[ $action == deploy && $apply == --from ]]; then
        [[ $# == 5 || ( $# == 6 && $6 == --apply ) ]] || fail 'expected --from AGENT_TEST_DIR MANIFEST_SHA256 [--apply]'
        from=$4; pin=$5; apply=${6:-}
        [[ $from == /* && $pin =~ ^[0-9a-f]{64}$ ]] || fail 'expected absolute bundle path and checksum'
        set -- "$action" "$target" ${apply:+"$apply"}
    fi
    case "$action" in
        -h|--help) usage; return ;;
        ready) [[ $# == 1 ]] || fail 'ready is read-only and checks the active release' ;;
        audit) (( $# <= 2 )) || fail 'audit is read-only' ;;
        deploy|rollback|verify)
            [[ $# == 2 || ( $# == 3 && $apply == --apply ) ]] || fail 'expected FULL_COMMIT and optional --apply'
            [[ $action != verify || $apply == --apply ]] || fail 'verify needs --apply' ;;
        *) usage >&2; exit 2 ;;
    esac
    [[ $action == ready || ( $action == audit && -z $target ) || $target =~ ^[0-9a-f]{40}$ ]] ||
        fail 'expected full lowercase commit'
    [[ $(hostname) == u25-claude1 && $EUID == 1000 && $(id -un) == matthew ]] ||
        fail 'run on u25-claude1 as matthew'
    if [[ $action == audit || $action == verify ]]; then
        collect audit
        [[ ${live[agent-test]} == "${target:-${live[agent-test]}}" ]] || fail 'unexpected active revision'
        if [[ $action == verify ]]; then
            for name in rch rchd rch-wkr; do wanted[$name]=${sums[$name]}; done
            verify_live
        fi
        return 0
    fi
    if [[ $action == rollback ]]; then state=recovery; fi
    if [[ $action == ready ]]; then state=readiness; fi
    exec 9</opt/rch
    flock -n 9 || fail 'another rollout in progress'
    collect "$state"
    if [[ $action == ready ]]; then target=${live[agent-test]}; fi
    echo "TARGET $action $target"
    # Pin the helper to this checkout before publishing a new bundle.
    lease_source=$(digest "$(dirname "${BASH_SOURCE[0]}")/rch-fleet-lease.rs")
    wanted[fleet-lease]=$(remote agent-test artifact "$target" fleet-lease checksum "$lease_source" </dev/null)
    if [[ $action == rollback ]]; then
        validate_release
    elif [[ -n $from ]]; then
        rows=$(remote agent-test bundle "$target" "$from" "$pin" inspect </dev/null)
        while read -r name hash; do
            [[ $name =~ ^(rch|rchd|rch-wkr)$ && $hash =~ ^[0-9a-f]{64}$ ]] || fail 'invalid bundle response'
            wanted[$name]=$hash
        done <<<"$rows"
    else
        for name in rch rchd rch-wkr; do
            wanted[$name]=$(remote agent-test artifact "$target" "$name" checksum </dev/null)
        done
    fi
    for name in rch rchd rch-wkr fleet-lease; do
        [[ ${wanted[$name]} =~ ^[0-9a-f]{64}$ ]] || fail "invalid hash for $name"
        echo "PIN $name ${wanted[$name]}"
    done
    if [[ -n $from && $apply == --apply ]]; then
        if [[ ${live[agent-test]} == "$target" ]]; then
            for name in rch rchd rch-wkr; do
                [[ ${wanted[$name]} == "${sums[$name]}" ]] || fail "$name differs from active build"
            done
        fi
        [[ $(remote agent-test bundle "$target" "$from" "$pin" publish </dev/null) == "$rows" ]] ||
            fail 'source changed before activation'
    fi
    if [[ $action != rollback && ${live[agent-test]} == "$target" ]]; then
        for name in rch rchd rch-wkr; do
            [[ ${wanted[$name]} == "${sums[$name]}" ]] || fail "$name differs from active build"
        done
        validate_release
        if (( ${#busy[@]} )); then
            echo "INPUTS VERIFIED $target. Wait for natural drain of ${busy[*]}." >&2
            return 3
        fi
        echo "READY $target — active files and maintenance inputs verified. No switch or restart."
        return 0
    fi
    echo 'Plan: worker first, then four staggered service restarts.'
    if [[ $apply != --apply ]]; then echo 'Read-only plan complete.'; return 0; fi
    for host in "${hosts[@]}"; do
        inventory "$host"
        if [[ $action == deploy ]]; then
            for name in "${tools[@]}"; do transfer "$host" "$name"; done
        fi
        if (( ${#units[@]} )); then transfer "$host" fleet-lease; fi
    done
    validate_release
    activate
    for host in "${hosts[@]}"; do remote "$host" wait_for_workers </dev/null; done
    collect audit
    verify_live
    echo "VERIFIED $target"
}

if [[ ${BASH_SOURCE[0]} == "$0" ]]; then main "$@"; fi

#!/usr/bin/env python3
"""Exercise the native Linux CLI force-stop path against owned child/socket fixtures.

No shared daemon or numeric process name is targeted. Cleanup signals only
unreaped Popen children created by this test, never a PID read from a fixture.
"""
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time
import unittest

REPO = Path(__file__).resolve().parents[1]
MAX_REPLY = 1024 * 1024


def resolve_rch_binary():
    if "--rch" in sys.argv:
        position = sys.argv.index("--rch")
        resolved = Path(sys.argv[position + 1]).resolve(strict=True)
        del sys.argv[position:position + 2]
        return str(resolved)
    candidates = []
    if os.environ.get("CARGO_BIN_EXE_rch"):
        candidates.append(Path(os.environ["CARGO_BIN_EXE_rch"]))
    if os.environ.get("CARGO_TARGET_DIR"):
        target_dir = Path(os.environ["CARGO_TARGET_DIR"])
        candidates.extend([target_dir / "debug/rch", target_dir / "release/rch"])
    candidates.extend([REPO / "target/debug/rch", REPO / "target/release/rch"])
    for candidate in candidates:
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate.resolve())
    return None


RCH = resolve_rch_binary()

DAEMON = r"""
import json, os, signal, socket, struct, sys, time, uuid
from urllib.parse import parse_qs
path, mode, recheck_flag, ready, marker, prepared = sys.argv[1:]
recheck_only = recheck_flag == '1'
incarnation = str(uuid.uuid4())
maintenance_owner = None
shutdown_committed = prepared == 'true'
listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
listener.bind(path)
listener.listen(8)
def admission_snapshot():
    state = 'shutting_down' if shutdown_committed else 'owned' if maintenance_owner else 'open'
    return {'success': True, 'status': state, 'message': None,
        'daemon_incarnation': incarnation, 'admission_closed': maintenance_owner is not None or shutdown_committed,
        'maintenance_closed': maintenance_owner is not None, 'ownership_failed': False,
        'ownership_error': None, 'shutdown_committed': shutdown_committed,
        'maintenance_owner': maintenance_owner, 'last_recovery': None,
        'restart_permitted': False, 'active_build_ids': [41], 'queued_build_ids': [],
        'client_lease_ids': [], 'client_lease_scan_error': None}
def term(_sig, _frame):
    with open(marker, 'a') as output:
        output.write('TERM\n')
    if mode == 'ignore':
        return
    listener.close()
    if mode != 'retain':
        try:
            os.unlink(path)
        except FileNotFoundError:
            pass
    if mode == 'replace_after_term':
        with open(path, 'w') as output:
            output.write('replacement evidence')
    sys.exit(0)
signal.signal(signal.SIGTERM, term)
status_calls = 0
with open(ready + '-pending', 'w') as output:
    with open('/proc/sys/kernel/random/boot_id') as source:
        boot = source.read().strip()
    with open('/proc/self/stat') as source:
        ticks = int(source.read().rsplit(')', 1)[1].split()[19])
    json.dump({'pid': os.getpid(), 'identity': '%s:%d' % (boot, ticks),
               'incarnation': incarnation}, output)
os.rename(ready + '-pending', ready)
while True:
    peer, _ = listener.accept()
    try:
        request = bytearray()
        while True:
            chunk = peer.recv(4096)
            if not chunk:
                break
            request.extend(chunk)
        if not request:
            continue
        method, target = request.decode().strip().split(' ', 1)
        route, _, query = target.partition('?')
        if route.startswith('/restart-admission') or route == '/shutdown':
            params = parse_qs(query)
            if method == 'POST':
                assert params['daemon_incarnation'] == [incarnation]
                token = params['token'][0]
                peer_pid = struct.unpack('3i', peer.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))[0]
                if route == '/restart-admission':
                    with open('/proc/sys/kernel/random/boot_id') as source:
                        boot = source.read().strip()
                    with open('/proc/%d/stat' % peer_pid) as source:
                        ticks = int(source.read().rsplit(')', 1)[1].split()[19])
                    assert params['owner_identity'] == ['%s:%d' % (boot, ticks)]
                    maintenance_owner = {'token': token, 'pid': peer_pid, 'purpose': 'stop',
                        'generation': 1, 'acquired_unix_ms': 1, 'deadline_unix_ms': 9999999999999,
                        'remaining_ms': 30000, 'owner_presence': 'live',
                        'process_identity': {'boot_id': boot, 'start': {'platform': 'linux', 'ticks': ticks}}}
                else:
                    assert maintenance_owner['token'] == token and maintenance_owner['pid'] == peer_pid
                    if route == '/restart-admission/release':
                        maintenance_owner = None
                    elif route == '/shutdown':
                        assert params.get('force') == ['true']
                        shutdown_committed = True
            admission = admission_snapshot()
            peer.sendall(b'HTTP/1.1 200 OK\r\n\r\n' + json.dumps(admission).encode())
            continue
        if request != b'GET /status\n':
            raise RuntimeError('unexpected mutating request: ' + repr(request))
        status_calls += 1
        effective = 'normal' if (recheck_only and status_calls == 1) else mode
        if effective == 'hang':
            time.sleep(10)
            continue
        if effective == 'lost':
            continue
        pid = os.getpid()
        reported_pid = int(effective.split(':', 1)[1]) if effective.startswith('peer:') else pid
        obj = {'daemon': {'pid': reported_pid, 'socket_path': path, 'uptime_secs': 1,
                         'version': 'test', 'started_at': '2026-01-01T00:00:00Z',
                         'workers_total': 0, 'workers_healthy': 0,
                         'slots_total': 0, 'slots_available': 0},
               'workers': [], 'active_builds': [], 'recent_builds': [], 'issues': [],
               'stats': {'total_builds': 0, 'success_count': 0, 'failure_count': 0,
                         'remote_count': 0, 'local_count': 0, 'avg_duration_ms': 0}}
        obj['admission'] = admission_snapshot()
        if effective == 'wrong_pid': obj['daemon']['pid'] = pid + 1
        if effective == 'zero_pid': obj['daemon']['pid'] = 0
        if effective == 'boolean_pid': obj['daemon']['pid'] = True
        if effective == 'wrong_path': obj['daemon']['socket_path'] = path + '-other'
        if effective == 'missing_pid': del obj['daemon']['pid']
        if effective == 'wrong_incarnation':
            obj['admission']['daemon_incarnation'] = str(uuid.uuid4())
        if effective == 'uncommitted_shutdown':
            obj['admission']['shutdown_committed'] = False
        payload = json.dumps(obj).encode()
        if effective == 'malformed': payload = b'{'
        if effective == 'duplicate': payload = ('{"daemon":{"pid":%d,"pid":%d,"socket_path":%s}}' % (pid, pid, json.dumps(path))).encode()
        if effective == 'oversized': payload = b' ' * (1024 * 1024 + 1)
        if effective == 'non_utf8': payload = b'\xff'
        status = b'500 Nope' if effective == 'http_error' else b'200 OK'
        if effective == 'replace_before_term':
            os.rename(path, path + '-original')
            with open(path, 'w') as output:
                output.write('replacement evidence')
        try:
            peer.sendall(b'HTTP/1.1 ' + status + b'\r\n\r\n' + payload)
        except (BrokenPipeError, ConnectionResetError):
            pass
    finally:
        peer.close()
"""


def endpoint_identity(path):
    try:
        info = os.lstat(path)
    except FileNotFoundError:
        return None
    return (info.st_dev, info.st_ino, info.st_uid)


class Fixture:
    def __init__(self, directory, mode="normal", name="daemon.sock", recheck_only=False,
                 committed=False):
        self.path = Path(directory) / name
        self.ready = Path(directory) / (name + "-ready")
        self.marker = Path(directory) / (name + "-signals")
        self.child = subprocess.Popen(
            [
                sys.executable, "-I", "-S", "-c", DAEMON, str(self.path), mode,
                "1" if recheck_only else "0", str(self.ready), str(self.marker),
                str(committed).lower(),
            ],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
        )
        deadline = time.monotonic() + 5
        while not self.ready.exists():
            if self.child.poll() is not None:
                raise AssertionError(self.child.stderr.read().decode())
            if time.monotonic() > deadline:
                self.close()
                raise AssertionError("fixture startup deadline")
            time.sleep(0.005)
        evidence = json.loads(self.ready.read_text())
        self.identity = evidence['identity']
        self.incarnation = evidence['incarnation']

    def close(self):
        if self.child.poll() is None:
            self.child.kill()
        self.child.wait(timeout=5)
        self.child.stderr.close()

    def probe_reply(self):
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as peer:
            peer.settimeout(0.5)
            peer.connect(str(self.path))
            peer.sendall(b"GET /restart-admission\n")
            peer.shutdown(socket.SHUT_WR)
            reply = bytearray()
            while chunk := peer.recv(4096):
                reply.extend(chunk)
                if len(reply) > MAX_REPLY:
                    raise AssertionError("fixture reply exceeded bound")
            return bytes(reply)

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()


def invoke_force_stop(root, socket_path):
    config = root / "config"
    config.mkdir(exist_ok=True)
    (config / "workers.toml").write_text("")
    guarded = root / "bin"
    guarded.mkdir(exist_ok=True)
    log = root / "unsafe-command"
    for name in ["kill", "pkill", "nohup", "rchd", "systemctl"]:
        script = guarded / name
        if name == "systemctl":
            script.write_text(
                '#!/bin/sh\ncase " $* " in\n'
                '*" show rchd "*) echo LoadState=not-found; exit 0;;\n'
                '*" is-enabled rchd "*) echo not-found; exit 1;;\n'
                'esac\nprintf attempted >> "$RCH_TEST_GUARD"\nexit 99\n'
            )
        else:
            script.write_text('#!/bin/sh\nprintf attempted >> "$RCH_TEST_GUARD"\nexit 99\n')
        script.chmod(0o700)
    env = {
        "PATH": str(guarded),
        "HOME": str(root),
        "RCH_CONFIG_DIR": str(config),
        "RCH_SOCKET_PATH": str(socket_path),
        "RCH_TEST_GUARD": str(log),
        "XDG_CONFIG_HOME": str(root / "xdg"),
        "XDG_DATA_HOME": str(root / "data"),
        "XDG_STATE_HOME": str(root / "state"),
        "XDG_RUNTIME_DIR": str(root / "run"),
    }
    output = subprocess.run(
        [RCH, "--json", "--no-self-healing", "daemon", "stop", "--force", "--yes"],
        env=env,
        cwd=root,
        capture_output=True,
        # A committed shutdown can need the native helper's 10-second exit
        # observation, the daemon's 31-second retirement budget, and bounded
        # lease cleanup before reporting that shutdown remains unconfirmed.
        timeout=75,
    )
    return output, log


def socket_tempdir():
    return tempfile.TemporaryDirectory(prefix="rch-fs-", dir="/tmp")


@unittest.skipUnless(sys.platform == "linux" and hasattr(os, "pidfd_open"), "Linux pidfd required")
@unittest.skipUnless(RCH, "build rch or supply --rch for the compiled CLI force-stop suite")
class NativeForceStop(unittest.TestCase):
    def test_real_term_requires_process_exit_and_natural_socket_retirement(self):
        for name in ["plain.sock", "p q.sock", "x:y.sock"]:
            with self.subTest(name=name), socket_tempdir() as root:
                root = Path(root)
                with Fixture(root, name=name) as daemon, Fixture(root, name="peer.sock") as peer:
                    output, log = invoke_force_stop(root, daemon.path)
                    self.assertFalse(log.exists(), (output.stdout, output.stderr))
                    self.assertEqual(output.returncode, 0, (output.stdout, output.stderr))
                    reply = json.loads(output.stdout)
                    self.assertTrue(reply["success"])
                    self.assertEqual(daemon.child.wait(timeout=2), 0)
                    self.assertFalse(daemon.path.exists())
                    self.assertEqual(daemon.marker.read_text(), "TERM\n")
                    self.assertIsNone(peer.child.poll())
                    self.assertTrue(peer.path.exists())
                    self.assertFalse(peer.marker.exists())

    def test_invalid_or_unbound_status_never_sends_a_signal(self):
        modes = [
            "wrong_pid", "zero_pid", "boolean_pid", "wrong_path", "missing_pid",
            "malformed", "duplicate", "oversized", "non_utf8", "http_error", "lost", "hang",
            "wrong_incarnation", "uncommitted_shutdown",
        ]
        for mode in modes:
            with self.subTest(mode=mode), socket_tempdir() as root:
                root = Path(root)
                with Fixture(root, mode, recheck_only=True) as daemon:
                    before = endpoint_identity(str(daemon.path))
                    output, log = invoke_force_stop(root, daemon.path)
                    self.assertFalse(log.exists())
                    self.assertNotEqual(output.returncode, 0, (output.stdout, output.stderr))
                    reply = json.loads(output.stdout)
                    self.assertFalse(reply["success"])
                    self.assertFalse(daemon.marker.exists())
                    self.assertEqual(endpoint_identity(str(daemon.path)), before)
                    self.assertTrue(daemon.probe_reply().startswith(b"HTTP/1.1 200 OK"))
                    self.assertIsNone(daemon.child.poll())

    def test_pid_is_bound_to_the_actual_socket_peer_before_term(self):
        with socket_tempdir() as root:
            root = Path(root)
            with Fixture(root, name="other.sock") as other:
                with Fixture(root, mode=f"peer:{other.child.pid}") as daemon:
                    output, log = invoke_force_stop(root, daemon.path)
                    self.assertFalse(log.exists())
                    self.assertNotEqual(output.returncode, 0)
                    for process in (daemon, other):
                        self.assertIsNone(process.child.poll())
                        self.assertFalse(process.marker.exists())
                        self.assertTrue(process.path.exists())

    def test_existing_socket_cannot_be_a_symlink_or_a_replacement(self):
        with socket_tempdir() as root:
            root = Path(root)
            with Fixture(root) as daemon:
                link = root / "link.sock"
                link.symlink_to(daemon.path)
                output, _ = invoke_force_stop(root, link)
                self.assertNotEqual(output.returncode, 0)
                self.assertTrue(link.is_symlink())
                self.assertFalse(daemon.marker.exists())
        with socket_tempdir() as root:
            root = Path(root)
            with Fixture(root, "replace_before_term", recheck_only=True) as daemon:
                output, _ = invoke_force_stop(root, daemon.path)
                self.assertNotEqual(output.returncode, 0)
                self.assertEqual(daemon.path.read_text(), "replacement evidence")
                self.assertFalse(daemon.marker.exists())
                self.assertIsNone(daemon.child.poll())

    def test_no_escalation_or_socket_removal_when_term_is_not_terminal(self):
        with socket_tempdir() as root:
            root = Path(root)
            with Fixture(root, "ignore") as daemon:
                before = endpoint_identity(str(daemon.path))
                output, _ = invoke_force_stop(root, daemon.path)
                self.assertNotEqual(output.returncode, 0)
                self.assertIsNone(daemon.child.poll())
                self.assertEqual(daemon.marker.read_text(), "TERM\n")
                self.assertEqual(endpoint_identity(str(daemon.path)), before)
        with socket_tempdir() as root:
            root = Path(root)
            with Fixture(root, "retain") as daemon:
                before = endpoint_identity(str(daemon.path))
                output, _ = invoke_force_stop(root, daemon.path)
                self.assertNotEqual(output.returncode, 0)
                self.assertEqual(daemon.child.wait(timeout=2), 0)
                self.assertEqual(endpoint_identity(str(daemon.path)), before)

    def test_endpoint_replacement_after_term_is_never_unlinked(self):
        with socket_tempdir() as root:
            root = Path(root)
            with Fixture(root, "replace_after_term") as daemon:
                output, _ = invoke_force_stop(root, daemon.path)
                self.assertNotEqual(output.returncode, 0)
                self.assertEqual(daemon.child.wait(timeout=2), 0)
                self.assertEqual(daemon.path.read_text(), "replacement evidence")


if __name__ == "__main__":
    if sys.platform != "linux" or not hasattr(os, "pidfd_open"):
        raise SystemExit("This mandatory native gate requires Linux pidfds and Python 3.9+")
    unittest.main(verbosity=2)

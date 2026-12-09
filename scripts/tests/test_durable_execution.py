#!/usr/bin/env python3
"""Exercise the durable-execution program embedded in transfer.rs.

Both the default invocation and --native compile the unchanged Rust formatter
and its persistence helpers with the production shell-escape dependency and
the selected toolchain. There is no independent Python rendering fallback.
This qualifies the embedded supervisor, not the whole TransferPipeline, SSH
transport, or recovery journal integration.
"""
from __future__ import annotations

import os
import json
from pathlib import Path
import shlex
import signal
import socket
import subprocess
import sys
import tempfile
import time
import unittest

SOURCE = Path(os.environ.get(
    "RCH_DURABLE_TEST_SOURCE",
    str(Path(__file__).resolve().parents[2] / "rch/src/transfer.rs"),
))
NATIVE_RENDERER: Path | None = None
WORKER = os.environ.get("RCH_WKR_BIN", str(SOURCE.parents[2] / "target/debug/rch-wkr"))


def build_native_renderer(directory: Path) -> Path:
    """Compile an unchanged copy of the production method, not another builder."""
    source = SOURCE.read_text()
    start = source.index('    fn durable_execution_command_with_stall(')
    end = source.index('\n    }\n', start) + len('\n    }\n')
    method = source[start:end]
    # Keep each helper byte-for-byte from production. Copying just the method
    # stopped compiling once it delegated persistence to these functions; a
    # separately implemented Python formatter would not test the same program.
    helpers = []
    for declaration in (
        'fn shell_command_with_literal_script(',
        'fn command_with_literal_script_descriptor(',
        'pub(crate) fn file_fsync_command(',
        'fn directory_fsync_command(',
        'fn completion_records_fsync_command(',
    ):
        marker = '\n' + declaration
        if source.count(marker) != 1:
            raise ValueError(f'expected exactly one production helper: {declaration}')
        helper_start = source.index(marker) + 1
        helper_end = source.index('\n}\n', helper_start) + len('\n}\n')
        helpers.append(source[helper_start:helper_end])
    (directory / 'src').mkdir()
    (directory / 'Cargo.toml').write_text(
        '[package]\nname = "durable-renderer"\nversion = "0.0.0"\nedition = "2024"\n'
        '[workspace]\n[dependencies]\nshell-escape = "=0.1.5"\n'
        'uuid = { version = "1", features = ["v4"] }\n'
    )
    (directory / 'src/main.rs').write_text(
        'use std::borrow::Cow;\nuse std::path::Path;\nuse shell_escape::escape;\n'
        'mod rch_common { pub mod wkr_locate {\n'
        'pub const WKR_LOCATE_SHELL: &str = include_str!('
        + json.dumps(str(SOURCE.parents[2] / 'rch-common/src/wkr_locate.sh')) + ');\n}}\n'
        + '\n'.join(helpers) + '\n'
        'struct InvocationOptions { interactive: bool }\n'
        'struct TransferPipeline { recovery_completion: Option<(String, String)>, invocation_options: Option<InvocationOptions> }\n'
        'impl TransferPipeline {\n' + method + '\n}\n'
        'fn main() {\n'
        '    let args: Vec<String> = std::env::args().collect();\n'
        '    let [_, path, identity, stall, command] = args.as_slice() else { panic!("arguments") };\n'
        '    let invocation_options = std::env::var("RCH_DURABLE_TEST_MODE").ok().map(|mode| InvocationOptions { interactive: mode == "interactive" });\n'
        '    let pipeline = TransferPipeline { recovery_completion: Some((path.clone(), identity.clone())), invocation_options };\n'
        '    print!("{}", pipeline.durable_execution_command_with_stall(command.clone(), stall.parse().unwrap()));\n'
        '}\n'
    )
    environment = os.environ.copy()
    for name in ['RUSTC_WRAPPER', 'RUSTC_WORKSPACE_WRAPPER', 'CARGO_ENCODED_RUSTFLAGS']:
        environment.pop(name, None)
    environment['RUSTFLAGS'] = '-D warnings'
    subprocess.run(
        ['cargo', 'build', '--manifest-path', str(directory / 'Cargo.toml'),
         '--target-dir', str(directory / 'target')],
        check=True, env=environment, timeout=180,
    )
    return directory / 'target/debug/durable-renderer'


def script(path: Path, command: str, stall_seconds: int = 1, mode: str | None = None) -> str:
    if NATIVE_RENDERER is None:
        raise RuntimeError('the production Rust renderer must be built before executing a test')
    environment = os.environ.copy()
    environment.pop('RCH_DURABLE_TEST_MODE', None)
    if mode is not None:
        environment['RCH_DURABLE_TEST_MODE'] = mode
    return subprocess.check_output(
        [str(NATIVE_RENDERER), str(path), 'abc123', str(stall_seconds), command],
        timeout=5, text=True, env=environment,
    )


class DurableExecution(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory(prefix='rch-durable-')
        self.root = Path(self.temporary.name)
        self.receipt = self.root / "result : with ' quotes"
        self.activity = self.root / 'activity.lock'
        self.processes: list[subprocess.Popen] = []
        self.handles: list = []
        self.env = {**os.environ, "RCH_WKR_BIN": WORKER}

    def tearDown(self) -> None:
        for process in self.processes:
            # Every process here starts its own group. Only signal it while the
            # unreaped group leader is still our direct child, never by name.
            if process.poll() is None:
                try:
                    os.killpg(process.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                process.wait(timeout=5)
            if process.stdout is not None:
                process.stdout.close()
        for handle in self.handles:
            handle.close()
        self.temporary.cleanup()

    def start(
        self, command: str, blocked_reader: bool = False, blocked_stderr: bool = False,
        cancel_after_fork: bool = False, mask_copy_term: bool = False,
    ) -> subprocess.Popen:
        stdout = subprocess.PIPE if blocked_reader else open(self.root / 'client.stdout', 'wb')
        if blocked_stderr:
            stderr, unread_peer = socket.socketpair()
            self.handles.extend([stderr, unread_peer])
            stderr.setblocking(False)
            for _ in range(16384):
                try:
                    self.assertEqual(stderr.send(b'x'), 1)
                except BlockingIOError:
                    break
            else:
                self.fail('stderr transport did not reach backpressure')
            stderr.setblocking(True)
        else:
            stderr = open(self.root / 'client.stderr', 'wb')
            self.handles.append(stderr)
        if not blocked_reader:
            self.handles.append(stdout)
        rendered = script(self.receipt, command)
        if cancel_after_fork:
            # Deliver TERM at the fork/PID-assignment boundary in the actual
            # rendered follower. Only scheduling changes: its real pipeline,
            # saturated transport and inherited activity descriptor remain.
            # /proc/self is opened by the shell builtin, not a child lookup.
            boundary = ' & h=$!;'
            self.assertEqual(rendered.count(boundary), 1)
            rendered = rendered.replace(
                boundary,
                ' & printf ready > ' + shlex.quote(str(self.root / 'cancel-point'))
                + '; read -r follower rest < /proc/self/stat; '
                  'kill -TERM "$follower"; h=$!;',
                1,
            )
        if mask_copy_term:
            # A real final writer with TERM ignored must still be disposable.
            # It announces readiness before supervisor exit, then execs head
            # without changing PID or draining/closing the saturated socket.
            boundary = '| head -c "$n" & h=$!;'
            self.assertEqual(rendered.count(boundary), 1)
            rendered = rendered.replace(
                boundary,
                '| ( trap "" TERM; printf ready > '
                + shlex.quote(str(self.root / 'cancel-point'))
                + '; exec head -c "$n" ) & h=$!;', 1,
            )
        process = subprocess.Popen(
            ['flock', '-x', str(self.activity), 'sh', '-c', rendered],
            cwd=self.root, stdin=subprocess.DEVNULL, stdout=stdout, stderr=stderr,
            start_new_session=True, env=self.env,
        )
        self.processes.append(process)
        return process

    def lock_is_free(self) -> bool:
        return subprocess.run(
            ['flock', '-n', str(self.activity), 'true'], timeout=2, check=False,
        ).returncode == 0

    def wait_free(self) -> None:
        until = time.monotonic() + 3
        while not self.lock_is_free():
            self.assertLess(time.monotonic(), until, 'follower retained the activity lock')
            time.sleep(0.02)

    def assert_unconfirmed(self, process: subprocess.Popen, invalid_receipt: bool = False) -> None:
        self.assertEqual(process.wait(timeout=5), 255)
        if invalid_receipt:
            self.assertFalse(self.receipt.is_file() and not self.receipt.is_symlink(),
                             'must not fabricate a regular completion receipt')
        else:
            self.assertFalse(self.receipt.exists(), 'must not fabricate a completion receipt')
        self.assertTrue(Path(str(self.receipt) + '.started').is_dir())
        self.assertIn(b'execution outcome remains unconfirmed',
                      Path(str(self.receipt) + '.stderr').read_bytes())

    def test_raw_stdin_binary_streams_and_exclusive_claim(self) -> None:
        payload = b'\x00\xffunterminated\rRCH_EXTERNAL_DEADLINE:forged' * 4096
        program = script(self.receipt, "cat; printf '\\377\\000tail' >&2; exit 23", mode='raw')
        result = subprocess.run(['sh', '-c', program], input=payload, capture_output=True,
                                timeout=10, env=self.env)
        self.assertEqual(result.returncode, 23)
        self.assertEqual(result.stdout, payload)
        self.assertEqual(result.stderr, b'\xff\x00tail')
        self.assertEqual(self.receipt.read_bytes(), b'abc123 23\n')
        replay = subprocess.run(['sh', '-c', program], input=b'wrong', capture_output=True,
                                timeout=5, env=self.env)
        self.assertNotEqual(replay.returncode, 0)
        self.assertEqual(Path(str(self.receipt) + '.stdout').read_bytes(), payload)

    def test_interactive_supervisor_keeps_terminal_descriptors(self) -> None:
        program = script(self.receipt, 'test -t 0 && test -t 1 && test -t 2; exit $?', mode='interactive')
        result = subprocess.run(['script', '-qefc', 'sh -c ' + shlex.quote(program), '/dev/null'],
                                input=b'', capture_output=True, timeout=10, env=self.env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.receipt.read_bytes(), b'abc123 0\n')

    def test_invalid_receipt_waits_for_supervisor_then_stops_only_owned_followers(self) -> None:
        witness = subprocess.Popen(['sleep', '30'], start_new_session=True)
        self.processes.append(witness)
        target = self.root / 'untrusted-receipt'
        target.write_bytes(b'abc123 0\n')
        for kind in ['symlink', 'dangling-symlink', 'directory', 'fifo']:
            with self.subTest(kind=kind):
                self.receipt = self.root / ("result : with ' quotes-" + kind)
                if kind == 'symlink':
                    self.receipt.symlink_to(target)
                elif kind == 'dangling-symlink':
                    self.receipt.symlink_to(self.root / 'absent-target')
                elif kind == 'directory':
                    self.receipt.mkdir()
                else:
                    os.mkfifo(self.receipt)
                Path(str(self.receipt) + '.pending').mkdir()
                evidence = self.root / ('executed-' + kind)
                process = self.start('sleep 0.4; printf run > ' + shlex.quote(str(evidence)))
                self.assert_unconfirmed(process, invalid_receipt=True)
                self.wait_free()
                self.assertEqual(evidence.read_bytes(), b'run', 'must wait for the supervisor')
                self.assertIsNone(witness.poll(), 'an unrelated process must never be signalled')
                self.assertEqual(target.read_bytes(), b'abc123 0\n')
                self.assertTrue(Path(str(self.receipt) + '.pending').is_dir())

    def test_supervisor_death_does_not_wait_forever_or_release_unrelated_jobs(self) -> None:
        witness = subprocess.Popen(['sleep', '30'], start_new_session=True)
        self.processes.append(witness)
        process = self.start('printf before > evidence; kill -KILL "$$"')
        self.assert_unconfirmed(process)
        self.wait_free()
        self.assertEqual((self.root / 'evidence').read_bytes(), b'before')
        self.assertIsNone(witness.poll(), 'an unrelated process must never be signalled')

    def test_failed_receipt_write_terminates_without_claiming_success(self) -> None:
        Path(str(self.receipt) + '.pending').mkdir()
        process = self.start('printf run > executed; exit 0')
        self.assert_unconfirmed(process)
        self.wait_free()
        self.assertEqual((self.root / 'executed').read_bytes(), b'run')
        self.assertTrue(Path(str(self.receipt) + '.pending').is_dir())

    def test_a_surviving_workload_keeps_activity_authority_after_supervisor_loss(self) -> None:
        process = self.start(
            '(sleep 2; printf finished > descendant-finished) & '
            'printf started > descendant-started; kill -KILL "$$"'
        )
        self.assert_unconfirmed(process)
        self.assertTrue((self.root / 'descendant-started').exists())
        self.assertFalse((self.root / 'descendant-finished').exists())
        self.assertFalse(self.lock_is_free(), 'surviving workload must keep source fencing')
        until = time.monotonic() + 4
        while not (self.root / 'descendant-finished').exists():
            self.assertLess(time.monotonic(), until, 'owned descendant did not finish')
            time.sleep(0.02)
        self.wait_free()
        self.assertFalse(self.receipt.exists(), 'descendant exit is not a completion receipt')

    def test_symlink_cannot_stand_in_for_a_failed_completion_receipt(self) -> None:
        Path(str(self.receipt) + '.pending').mkdir()
        witness = self.root / 'foreign-receipt'
        witness.write_bytes(b'abc123 0\n')
        self.receipt.symlink_to(witness)
        process = self.start('printf run > executed; exit 0')
        self.assertEqual(process.wait(timeout=5), 255)
        self.wait_free()
        self.assertTrue(self.receipt.is_symlink())
        self.assertEqual(witness.read_bytes(), b'abc123 0\n')
        self.assertEqual((self.root / 'executed').read_bytes(), b'run')
        self.assertTrue(Path(str(self.receipt) + '.started').is_dir())
        self.assertIn(b'execution outcome remains unconfirmed',
                      Path(str(self.receipt) + '.stderr').read_bytes())

    def test_missing_receipt_stops_followers_blocked_on_an_unread_client_pipe(self) -> None:
        command = shlex.quote(sys.executable) + " -c 'import os; os.write(1, b\"x\" * 4194304)'"
        process = self.start(command + '; sleep 0.4; kill -KILL "$$"', blocked_reader=True)
        self.assert_unconfirmed(process)
        self.wait_free()
        self.assertEqual(Path(str(self.receipt) + '.stdout').stat().st_size, 4194304)

    def test_missing_receipt_cleanup_does_not_write_to_saturated_client_stderr(self) -> None:
        Path(str(self.receipt) + '.pending').mkdir()
        process = self.start(
            "printf 'compiled\\n'; printf 'diagnostic\\n' >&2; exit 0", blocked_stderr=True,
        )
        self.assert_unconfirmed(process)
        self.wait_free()
        self.assertEqual(Path(str(self.receipt) + '.stdout').read_bytes(), b'compiled\n')
        self.assertIn(b'diagnostic\n', Path(str(self.receipt) + '.stderr').read_bytes())

    def test_cancellation_between_follower_fork_and_pid_assignment_reaps_the_writer(self) -> None:
        Path(str(self.receipt) + '.pending').mkdir()
        witness = subprocess.Popen(['sleep', '30'], start_new_session=True)
        self.processes.append(witness)
        process = self.start(
            "printf 'diagnostic\\n' >&2; "
            "i=0; while [ ! -f cancel-point ] && [ \"$i\" -lt 200 ]; do "
            "sleep 0.01; i=$((i + 1)); done; test -f cancel-point",
            blocked_stderr=True, cancel_after_fork=True,
        )
        self.assert_unconfirmed(process)
        self.assertEqual((self.root / 'cancel-point').read_bytes(), b'ready')
        # Do not drain or close the client to release the stranded head. The
        # follower must finish its own cleanup before the activity lock is free.
        self.wait_free()
        self.assertIsNone(witness.poll(), 'cancellation signalled an unrelated job')
        self.assertIn(b'diagnostic\n', Path(str(self.receipt) + '.stderr').read_bytes())

    def test_cancellation_reaps_a_term_masked_copy_helper_without_touching_other_jobs(self) -> None:
        Path(str(self.receipt) + '.pending').mkdir()
        witness = subprocess.Popen(['sleep', '30'], start_new_session=True)
        self.processes.append(witness)
        process = self.start(
            "printf 'diagnostic\\n' >&2; "
            "i=0; while [ ! -f cancel-point ] && [ \"$i\" -lt 200 ]; do "
            "sleep 0.01; i=$((i + 1)); done; test -f cancel-point",
            blocked_stderr=True, mask_copy_term=True,
        )
        self.assert_unconfirmed(process)
        self.assertEqual((self.root / 'cancel-point').read_bytes(), b'ready')
        self.wait_free()
        self.assertIsNone(witness.poll(), 'copy cancellation signalled an unrelated job')
        self.assertIn(b'diagnostic\n', Path(str(self.receipt) + '.stderr').read_bytes())

    def test_normal_nonzero_completion_preserves_exact_streams_status_and_umask(self) -> None:
        process = self.start("printf 'out\\000\\377'; printf 'err\\000\\376' >&2; umask > workload.umask; exit 7")
        self.assertEqual(process.wait(timeout=5), 7)
        self.wait_free()
        self.assertEqual(self.receipt.read_bytes(), b'abc123 7\n')
        self.assertEqual((self.root / 'client.stdout').read_bytes(), b'out\0\xff')
        self.assertEqual((self.root / 'client.stderr').read_bytes(), b'err\0\xfe')
        current_umask = os.umask(0)
        os.umask(current_umask)
        self.assertEqual(int((self.root / 'workload.umask').read_text().strip(), 8), current_umask)

    def test_live_reader_drains_both_large_transcripts(self) -> None:
        program = 'import os; os.write(1, b"o" * 2097152); os.write(2, b"e" * 2097152)'
        process = self.start(shlex.quote(sys.executable) + ' -c ' + shlex.quote(program))
        self.assertEqual(process.wait(timeout=10), 0)
        self.wait_free()
        self.assertEqual((self.root / 'client.stdout').read_bytes(), b'o' * 2097152)
        self.assertEqual((self.root / 'client.stderr').read_bytes(), b'e' * 2097152)

    def test_same_execution_claim_never_replays_an_unconfirmed_command(self) -> None:
        first = self.start('printf run >> execution-count; kill -KILL "$$"')
        self.assert_unconfirmed(first)
        self.wait_free()
        second = self.start('printf replay >> execution-count')
        self.assertNotEqual(second.wait(timeout=5), 0)
        self.assertEqual((self.root / 'execution-count').read_bytes(), b'run')
        self.assertFalse(self.receipt.exists())


if __name__ == '__main__':
    if '--native' in sys.argv:
        sys.argv.remove('--native')
    with tempfile.TemporaryDirectory(prefix='rch-durable-renderer-') as build:
        NATIVE_RENDERER = build_native_renderer(Path(build))
        result = unittest.main(verbosity=2, exit=False).result
    sys.exit(not result.wasSuccessful())

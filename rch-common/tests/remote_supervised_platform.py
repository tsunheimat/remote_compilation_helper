#!/usr/bin/env python3
"""Run the exact embedded rch-build supervisor, not the legacy watchdog tail.

SupervisedPlatform uses native Linux/macOS identities without platform mocks.
Complete-witness helper controls use a stable, owned native group; the other
cases retain the real supervisor/watchdog, including incomplete-census refusal.
DarwinPrimitives selects Darwin's portable syscall adapters explicitly, also
on Linux; those tests are not native libproc or macOS qualification. Darwin
needs the candidate rch-wkr and Python 3.7+ (the harness needs Python 3.9+).
RCH_TEST_NO_TIMEOUT=1 removes GNU timeout aliases from PATH on either OS.
"""
import json
import os
import runpy
from pathlib import Path
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest
import venv

# Explicit file loading also works under -I and never writes source bytecode.
_protocol_support = runpy.run_path(str(Path(__file__).with_name("remote_process_platform.py")))
assemble_protocol = _protocol_support["assemble_protocol"]
quote_protocol_source = _protocol_support["quote_protocol_source"]
replace_protocol_source = _protocol_support["replace_protocol_source"]

SOURCE = Path(__file__).resolve().parents[1] / "src"
SHELL = os.environ.get("RCH_TEST_SHELL", "/bin/sh")
CORE = (SOURCE / "remote_process.sh").read_text()


PROTOCOL = assemble_protocol()


class SupervisedPlatform(unittest.TestCase):
    def setUp(self):
        # Retain failure receipts for diagnosis. Only our direct supervisor
        # children are signalled during cleanup; their own watchdog owns work.
        evidence = os.environ.get("RCH_TEST_EVIDENCE_ROOT")
        if evidence:
            self.assertTrue(Path(evidence).is_absolute(), "evidence root must be absolute")
            Path(evidence).mkdir(parents=True, exist_ok=True)
        self.root = Path(tempfile.mkdtemp(prefix="rch-supervised-platform-", dir=evidence))
        self.receipt = self.root / "receipt"
        self.ready = self.root / "ready"
        self.release = self.root / "release"
        self.children = []
        self.env = dict(os.environ, HOME=str(self.root), TMPDIR=str(self.root))
        if evidence:
            self.env['RCH_TEST_OBSERVATION_TRACE'] = str(self.root / 'observations.log')
            (self.root / 'case.json').write_text(json.dumps({
                'case': self.id(), 'shell': SHELL,
                'no_gnu_timeout': os.environ.get('RCH_TEST_NO_TIMEOUT') == '1',
            }))
        if os.environ.get("RCH_TEST_NO_TIMEOUT") == "1":
            binaries = self.root / "bin"
            binaries.mkdir()
            for tool in ("awk", "cat", "cmp", "id", "mkdir", "mkfifo", "mktemp",
                         "mv", "ps", "python3", "rch-wkr", "rm", "rmdir", "setsid",
                         "sh", "sleep", "stat", "tr", "uname", "wc"):
                resolved = shutil.which(tool)
                if resolved:
                    (binaries / tool).symlink_to(resolved)
            self.env["PATH"] = str(binaries)
            for tool in ("timeout", "gtimeout", "gnutimeout"):
                self.assertIsNone(shutil.which(tool, path=self.env["PATH"]))
        self.addCleanup(self.cleanup_owned)

    def cleanup_owned(self):
        for child in self.children:
            if child.poll() is None:
                child.kill()
            child.wait(timeout=15)
        if self.receipt.exists():
            # An exact fresh-channel recovery, never a blind killpg(record).
            self.cancel("kill")

    def diagnostic_protocol(self, protocol):
        # Test-only observation, not replacement evidence: call the unchanged
        # native functions once and preserve their exit/stdout/stderr. Capture
        # failed exchanges and unavailable census snapshots out-of-band, so a
        # hosted failure is diagnosable instead of discarding its /tmp tree.
        if not self.env.get('RCH_TEST_OBSERVATION_TRACE'):
            return protocol
        for name in ('rch_group_state', 'rch_control_capture'):
            declaration = name + '() {'
            protocol = replace_protocol_source(
                protocol, declaration, name + '_diagnostic_original() {')
        wrappers = r'''
rch_group_state() {
    rch_group_state_diagnostic_original
    rch_fixture_diagnostic_state=$?
    if [ "$rch_fixture_diagnostic_state" = 2 ]; then
        {
            printf 'CENSUS_UNAVAILABLE observer=%s group=%s identified=%s\n' "$$" "${rch_pgid-}" "${rch_identified-}"
            printf 'LAST_SNAPSHOT_MAY_BE_STALE\n%s\nEND_SNAPSHOT\n' "${rch_snapshot-}"
        } >> "$RCH_TEST_OBSERVATION_TRACE" 2>/dev/null || :
    fi
    return "$rch_fixture_diagnostic_state"
}
rch_control_capture() {
    rch_control_capture_diagnostic_original "$@"
    rch_fixture_diagnostic_capture=$?
    if [ "$rch_fixture_diagnostic_capture" != 0 ]; then
        printf 'CAPTURE_FAILED observer=%s status=%s budget=%s executable=%s\n' \
            "$$" "$rch_fixture_diagnostic_capture" "${1-}" "${2-}" \
            >> "$RCH_TEST_OBSERVATION_TRACE" 2>/dev/null || :
    fi
    return "$rch_fixture_diagnostic_capture"
}
'''
        boundary = 'rch_scope_launch_supervise() {'
        return replace_protocol_source(protocol, boundary, wrappers + '\n' + boundary)

    def start(self, payload, seconds=0, prefix="", stdin=subprocess.DEVNULL,
              protocol=PROTOCOL, diagnostic=None):
        protocol = self.diagnostic_protocol(protocol)
        out = open(self.root / f"out-{len(self.children)}", "w+b")
        err = open(self.root / f"err-{len(self.children)}", "w+b")
        self.addCleanup(out.close)
        self.addCleanup(err.close)
        child = subprocess.Popen(
            [SHELL, "-c", "exec 3>&2\n" + prefix + "\n" + protocol + "\nexit 79\n",
             "rch-build", str(self.receipt), str(seconds), "RCH_TEST_DEADLINE",
             "115", SHELL, "-c", payload],
            env=self.env, stdin=stdin, stdout=out, stderr=err if diagnostic is None else diagnostic,
            start_new_session=True,
        )
        self.children.append(child)
        return child, out, err

    def contents(self, file):
        file.flush()
        file.seek(0)
        return file.read()

    def finish(self, run, status=0):
        child, out, err = run
        actual = child.wait(timeout=20)
        self.assertEqual(actual, status, self.contents(err).decode(errors="replace"))
        return self.contents(out), self.contents(err)

    def wait_ready(self, child):
        until = time.monotonic() + 15
        while not self.ready.exists():
            status = child.poll()
            if status is not None:
                error = self.root / f"err-{self.children.index(child)}"
                with error.open('rb') as stream:
                    stream.seek(0, os.SEEK_END)
                    stream.seek(max(0, stream.tell() - 4096))
                    diagnostic = stream.read().decode(errors='replace')
                self.fail(f"setup failed ({status}); fixtures: {self.root}; stderr: {diagnostic}")
            self.assertLess(time.monotonic(), until, f"setup stalled: {self.root}")
            time.sleep(.02)
        self.assertTrue(self.receipt.exists())
        self.assertTrue(Path(str(self.receipt) + ".supervisor.v1/go").exists())

    def blocking_payload(self):
        return (f"printf ready > {shlex.quote(str(self.ready))}; "
                f"while [ ! -f {shlex.quote(str(self.release))} ]; do sleep .1; done")

    def observe(self, body, protocol=PROTOCOL, timeout=30):
        protocol = self.diagnostic_protocol(protocol)
        return subprocess.run([SHELL, "-c", protocol + "\n" + body], env=self.env,
                              capture_output=True, timeout=timeout)

    def start_stable_witness(self):
        # Complete collection needs a stable census. The real supervisor's
        # watchdog repeatedly starts short-lived helpers; their disappearance
        # correctly refuses partial witnesses and selects immediate KILL. That
        # is not a valid positive fixture for an assertion requiring TERM.
        # This one-process native group has a genuine production identity
        # record and no changing descendants. Other tests still exercise the
        # entire supervisor/watchdog, deadlines and incomplete-census behavior.
        out = open(self.root / f"out-{len(self.children)}", "w+b")
        err = open(self.root / f"err-{len(self.children)}", "w+b")
        self.addCleanup(out.close)
        self.addCleanup(err.close)
        payload = ("import pathlib, signal, sys; "
                   "pathlib.Path(sys.argv[1]).write_text('ready'); signal.pause()")
        child = subprocess.Popen(
            [SHELL, "-c", self.diagnostic_protocol(PROTOCOL) + '\nrch_remote_record "$1" 115 || exit $?; '
             'exec "$2" -I -S -c "$3" "$4"',
             "rch-stable-witness", str(self.receipt), sys.executable, payload, str(self.ready)],
            env=self.env, stdin=subprocess.DEVNULL, stdout=out, stderr=err,
            start_new_session=True,
        )
        self.children.append(child)
        until = time.monotonic() + 15
        while not self.ready.exists():
            self.assertIsNone(child.poll(), self.contents(err).decode(errors="replace"))
            self.assertLess(time.monotonic(), until, f"native group setup stalled: {self.root}")
            time.sleep(.02)
        self.assertTrue(self.receipt.exists())
        return child, out, err

    def observe_capture_fault(self, body, timeout=30):
        # Restrict exchange faults to the bounded witness helper. Darwin also
        # uses rch_control_capture for native leader identity; corrupting that
        # unrelated 1s call tests missing authority (43), not invalid witnesses.
        marker = "rch_control_capture() {"
        self.assertEqual(CORE.count(marker), 1)
        core = CORE.replace(marker, "rch_fixture_real_capture() {", 1)
        trace = shlex.quote(str(self.root / "capture-exchanges"))
        core += '''
rch_control_capture() {
    case "${1-}" in
    [1-8]s)
        if [ "${rch_fixture_capture_status+x}" = x ] &&
            [ "${2-}:${3-}:${5-}" = '/bin/sh:-c:rch-witnesses' ]; then
            printf '%s\\n' "$rch_fixture_capture_status" >> ''' + trace + '''
            printf '%s\\n' "$rch_fixture_capture_output"
            return "$rch_fixture_capture_status"
        fi ;;
    esac
    rch_fixture_real_capture "$@"
}
'''
        return self.observe(body, protocol=replace_protocol_source(PROTOCOL, CORE, core), timeout=timeout)

    def observe_live_capture_fault(self, body, budget=5):
        # Malformed-reply tests need an authenticated LIVE census as setup.
        # Darwin can legitimately report unknown for a global ps snapshot; do
        # not confuse an unavailable prerequisite with the injected reply's
        # verdict. Only that pre-fault unknown is retried, within a SINGLE
        # five-second bound (stricter than observe's former 30-second limit).
        # A disappeared/invalid owner or any result AFTER injection is returned
        # once, never retried into a green test. All six fault deliveries are
        # still counted independently by capture-exchanges.
        prefix = f'''
rch_read_record {shlex.quote(str(self.receipt))} 115 || exit 80
rch_group_state
case "$?" in
    1) ;;
    2) printf 'RCH_FIXTURE_CENSUS_UNAVAILABLE\\n' >&2; exit 79 ;;
    *) exit 81 ;;
esac
'''
        until = time.monotonic() + budget
        unavailable = 0
        while True:
            remaining = until - time.monotonic()
            self.assertGreater(remaining, 0,
                               f"live witness setup not confirmed; unknown={unavailable}; fixture={self.root}")
            try:
                result = self.observe_capture_fault(prefix + body, timeout=remaining)
            except subprocess.TimeoutExpired:
                self.fail(f"live witness setup/exchange exceeded its total bound; fixture={self.root}")
            self.assertLess(time.monotonic(), until, "late witness fixture evidence")
            if (result.returncode != 79 or result.stdout or
                    result.stderr != b'RCH_FIXTURE_CENSUS_UNAVAILABLE\n'):
                return result
            unavailable += 1
            time.sleep(min(.05, max(0, until - time.monotonic())))

    def cancel(self, mode="term"):
        return self.observe(f"rch_remote_cancel {shlex.quote(str(self.receipt))} 115 {mode}")

    def assert_empty(self):
        result = self.observe(
            f"rch_read_record {shlex.quote(str(self.receipt))} 115 || exit $?; rch_group_state")
        self.assertEqual(result.returncode, 0, result.stderr)

    def assert_crash_cleanup(self, until):
        # A killed leader does not produce a terminal-success acknowledgement.
        # Its surviving watchdog cleans asynchronously. Within the caller's
        # ORIGINAL crash budget, require a fresh affirmative empty census;
        # neither a live group nor unavailable evidence is success. Normal
        # successful-completion tests still use immediate assert_empty().
        states = []
        diagnostic = b''
        while True:
            remaining = until - time.monotonic()
            self.assertGreater(remaining, 0,
                               f"crash cleanup not confirmed; states={states}; "
                               f"stderr={diagnostic!r}; fixture={self.root}")
            try:
                result = self.observe(
                    f"rch_read_record {shlex.quote(str(self.receipt))} 115 || exit $?; rch_group_state",
                    timeout=remaining,
                )
            except subprocess.TimeoutExpired:
                self.fail(f"crash cleanup observer exceeded its total deadline; states={states}; "
                          f"fixture={self.root}")
            states.append(result.returncode)
            diagnostic = result.stderr[-4096:]
            self.assertLess(time.monotonic(), until, f"late cleanup evidence: {states}")
            self.assertIn(result.returncode, (0, 1, 2), diagnostic)
            if result.returncode == 0:
                return states
            time.sleep(min(.05, max(0, until - time.monotonic())))

    def test_crash_cleanup_requires_positive_census_and_preserves_total_deadline(self):
        from unittest.mock import patch

        run = self.start_stable_witness()
        # A real live group cannot pass merely by exhausting the wait budget.
        with self.assertRaises(AssertionError):
            self.assert_crash_cleanup(time.monotonic() + .2)
        self.assertIsNone(run[0].poll())
        self.assertEqual(self.cancel("kill").returncode, 0)
        run[0].wait(timeout=5)
        native_observe = self.observe
        calls = []

        def transient(body, **kwargs):
            calls.append(body)
            if len(calls) == 1:
                return subprocess.CompletedProcess([], 2, b'', b'explicit unavailable-census fault')
            return native_observe(body, **kwargs)

        # Exactly one injected unavailable observation followed by real native
        # absence is a valid asynchronous cleanup, not an unknown-as-success.
        with patch.object(self, 'observe', side_effect=transient):
            states = self.assert_crash_cleanup(time.monotonic() + 8)
        self.assertEqual(states[0], 2)
        self.assertEqual(states[-1], 0)
        self.assertGreaterEqual(len(calls), 2)
        with patch.object(self, 'observe', return_value=subprocess.CompletedProcess([], 2, b'', b'unknown')):
            with self.assertRaises(AssertionError):
                self.assert_crash_cleanup(time.monotonic() + .1)
        with patch.object(self, 'observe', return_value=subprocess.CompletedProcess([], 43, b'', b'wrong identity')):
            with self.assertRaises(AssertionError):
                self.assert_crash_cleanup(time.monotonic() + 8)
        with patch.object(self, 'observe', side_effect=subprocess.TimeoutExpired('owned census', .1)):
            with self.assertRaises(AssertionError):
                self.assert_crash_cleanup(time.monotonic() + .1)

    def test_observer_diagnostics_preserve_status_and_streams_without_authority(self):
        trace = self.root / 'diagnostic-control.log'
        for body in (
            "rch_control_capture 1s /bin/sh -c 'printf native-success'",
            "rch_control_capture 1s /bin/sh -c 'printf native-refusal; exit 7'",
            "rch_check_procfs_namespace() { return 1; }; rch_group_state",
        ):
            self.env.pop('RCH_TEST_OBSERVATION_TRACE', None)
            baseline = self.observe(body)
            self.env['RCH_TEST_OBSERVATION_TRACE'] = str(trace)
            diagnosed = self.observe(body)
            self.assertEqual((diagnosed.returncode, diagnosed.stdout, diagnosed.stderr),
                             (baseline.returncode, baseline.stdout, baseline.stderr))
        text = trace.read_text()
        self.assertIn('status=7 budget=1s executable=/bin/sh', text)
        self.assertIn('CENSUS_UNAVAILABLE', text)
        self.assertNotIn('native-refusal', text, "diagnostics do not copy captured command content")
        self.assertFalse(self.receipt.exists(), "observability must not fabricate an execution record")

    def test_status_and_binary_stdin_survive_supervision(self):
        data = b"original\x00input\nlast\xff"
        with tempfile.TemporaryFile() as source:
            source.write(b"consumed:" + data)
            source.seek(len(b"consumed:"))
            out, err = self.finish(self.start("cat; printf diagnostic >&2; exit 7", stdin=source), 7)
        self.assertEqual(out, data)
        self.assertEqual(err, b"diagnostic")
        self.assert_empty()

    def test_completion_stops_background_members_before_success(self):
        late = self.root / "late-write"
        payload = (f"(trap '' TERM; sleep 2; printf leaked > {shlex.quote(str(late))}) "
                   "</dev/null >/dev/null 2>&1 & exit 0")
        self.finish(self.start(payload))
        self.assert_empty()
        time.sleep(2.1)
        self.assertFalse(late.exists(), "compiler descendant wrote after terminal success")

    def test_parent_sigkill_is_cleaned_by_in_group_watchdog(self):
        run = self.start(self.blocking_payload())
        self.wait_ready(run[0])
        run[0].kill()
        run[0].wait(timeout=5)
        until = time.monotonic() + 15
        while True:
            result = self.observe(
                f"rch_read_record {shlex.quote(str(self.receipt))} 115 || exit $?; rch_group_state")
            if result.returncode == 0:
                break
            self.assertLess(time.monotonic(), until, result.stderr)
            time.sleep(.05)

    def test_leader_crash_without_deadline_is_cleaned_by_surviving_watchdog(self):
        # A test-only last-resort guard prevents the broken incumbent from
        # leaving a permanent orphan. It signals only its own live group.
        # The real watchdog must prove cleanup long BEFORE this guard fires.
        payload = "(sleep 12; kill -KILL 0) & " + self.blocking_payload()
        run = self.start(payload, seconds=0)
        self.wait_ready(run[0])
        result = self.observe(
            f"rch_read_record {shlex.quote(str(self.receipt))} 115 || exit $?; "
            'rch_remote_leader_matches || exit 43; kill -KILL "$rch_pgid"')
        self.assertEqual(result.returncode, 0, result.stderr)
        started = time.monotonic()
        self.assertNotEqual(run[0].wait(timeout=8), 0)
        self.assert_crash_cleanup(started + 8)
        self.assertLess(time.monotonic() - started, 8)

    def test_deadline_stops_group_and_emits_marker(self):
        run = self.start(self.blocking_payload(), seconds=2)
        self.wait_ready(run[0])
        _, err = self.finish(run, 137)
        self.assertIn(b"RCH_TEST_DEADLINE\n", err)
        self.assert_empty()
        self.assertEqual(self.cancel("kill").returncode, 0)

    def test_supervisor_term_cleans_group(self):
        run = self.start(self.blocking_payload())
        self.wait_ready(run[0])
        run[0].send_signal(signal.SIGTERM)
        self.finish(run, 143)
        self.assert_empty()

    def test_fresh_channel_cancellation_cannot_be_success(self):
        run = self.start(self.blocking_payload())
        self.wait_ready(run[0])
        result = self.cancel()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotEqual(run[0].wait(timeout=15), 0)
        self.assert_empty()

    def cancel_with_probe(self, probe, unavailable_after_kill=False, resume_before_term=False):
        # Fault injection is confined to the cancelling channel. Launch,
        # leader identity, actual signals and the final census remain native.
        # Put it in the literal shared source so a bounded collector sees the
        # same observation backend as its parent, not a special test path.
        core = CORE.replace("rch_read_process() {", "rch_real_read_process() {")
        core += "\n" + probe
        trace = self.root / "signals"
        outcomes = shlex.quote(str(self.root / "signal-outcomes"))
        core = core.replace("rch_signal_group() {", "rch_real_signal_group() {")
        resume = '''
if [ "$1" = TERM ]; then
    rch_posix_signal_authorized TERM || return $?
    kill -CONT -"$rch_pgid" || return 44
fi
''' if resume_before_term else ""
        core += ("\nrch_fixture_killed=0\nrch_signal_group() { printf '%s\\n' \"$1\" >> "
                 + shlex.quote(str(trace)) + '; ' + resume + 'rch_real_signal_group "$@"; '
                 'rch_fixture_signal_status=$?; printf "%s:%s\\n" "$1" "$rch_fixture_signal_status" >> '
                 + outcomes + '; [ "$1:$rch_fixture_signal_status" != KILL:0 ] || rch_fixture_killed=1; '
                 'return "$rch_fixture_signal_status"; }\n')
        if unavailable_after_kill:
            # Only the cancelling channel's first post-KILL census is replaced.
            # The real authorized signal and independent recovery observation
            # below remain native. This must produce refusal44, never success.
            core = core.replace("rch_group_state() {", "rch_fixture_group_state() {", 1)
            core += '''
rch_fixture_unknown=0
rch_group_state() {
    if [ "$rch_fixture_killed" = 1 ] && [ "$rch_fixture_unknown" = 0 ]; then
        rch_fixture_unknown=1
        printf 'RCH_FIXTURE_POST_KILL_UNKNOWN\\n' >&2
        return 2
    fi
    rch_fixture_group_state
}
'''
        script = self.diagnostic_protocol(replace_protocol_source(PROTOCOL, CORE, core)) + (
            f"\nrch_remote_cancel {shlex.quote(str(self.receipt))} 115 term")
        started = time.monotonic()
        self.cancel_started = started
        result = subprocess.run([SHELL, "-c", script], env=self.env,
                                capture_output=True, timeout=25)
        elapsed = time.monotonic() - started
        return result, elapsed, trace.read_text() if trace.exists() else ""

    def assert_bounded_kill(self, run, result, elapsed, signals):
        # The cancellation API must never claim success on unavailable census.
        # A valid44 AFTER an authenticated KILL is unconfirmed, not a retry of
        # the workload or permission to ignore liveness. Confirm actual native
        # absence on a fresh observation within the ORIGINAL10s total budget.
        self.assertIn(result.returncode, (0, 44), result.stderr)
        self.assertLess(elapsed, 10, "member observation consumed the recovery budget")
        self.assertEqual(signals, "KILL\n", "partial collection must not authorize TERM")
        self.assertEqual((self.root / "signal-outcomes").read_text().splitlines(), ["KILL:0"],
                         "an attempted or refused signal is not delivered cancellation")
        until = self.cancel_started + 10
        if result.returncode == 0:
            self.assert_empty()
        else:
            self.assert_crash_cleanup(until)
        remaining = until - time.monotonic()
        self.assertGreater(remaining, 0, "cleanup exceeded original cancellation budget")
        self.assertNotEqual(run[0].wait(timeout=remaining), 0)
        self.assertLess(time.monotonic(), until)

    def test_stalled_member_probe_cannot_starve_cancellation(self):
        run = self.start(
            f"trap '' TERM; echo $$ > {shlex.quote(str(self.ready))}; "
            "while :; do sleep 1; done")
        self.wait_ready(run[0])
        member = int(self.ready.read_text())
        result, elapsed, signals = self.cancel_with_probe(f'''
rch_read_process() {{
    if [ "$1" = {member} ]; then sleep 15; fi
    rch_real_read_process "$1"
}}
''')
        self.assert_bounded_kill(run, result, elapsed, signals)

    def test_post_kill_unknown_stays_refused_until_separate_native_confirmation(self):
        from unittest.mock import patch

        run = self.start(self.blocking_payload())
        self.wait_ready(run[0])
        # Deliberately unavailable witnesses require the independently verified
        # leader's immediate KILL. No fabricated process identities or signals.
        result, elapsed, signals = self.cancel_with_probe('''
rch_read_process() {
    [ "$1" = "$rch_pgid" ] || return 1
    rch_real_read_process "$1"
}
''', unavailable_after_kill=True)
        self.assertEqual(result.returncode, 44, result.stderr)
        self.assertIn(b'RCH_FIXTURE_POST_KILL_UNKNOWN', result.stderr)
        self.assert_bounded_kill(run, result, elapsed, signals)
        # Refusal remains refusal even after separate cleanup confirmation.
        self.assertEqual(result.returncode, 44)
        with self.assertRaises(AssertionError):
            self.assert_bounded_kill(run, result, elapsed, '')
        with patch.object(self, 'assert_crash_cleanup', side_effect=AssertionError('still live/unknown')):
            with self.assertRaises(AssertionError):
                self.assert_bounded_kill(run, result, elapsed, signals)
        with patch.object(self, 'cancel_started', time.monotonic() - 11):
            with self.assertRaises(AssertionError):
                self.assert_bounded_kill(run, result, elapsed, signals)
        self.assert_empty()

    def test_large_group_has_one_collection_budget_not_one_per_member(self):
        run = self.start(
            "trap '' TERM; i=0; while [ \"$i\" -lt 32 ]; do sleep 60 & i=$((i+1)); done; "
            + self.blocking_payload())
        self.wait_ready(run[0])
        result, elapsed, signals = self.cancel_with_probe('''
# Fix this fault workload at one 3s collection budget. Host load can otherwise
# expand the adaptive budget to 8s before census and cleanup; adaptation has
# separate production-budget coverage. Identity, signals and census stay real.
rch_observation_budget() { rch_observation_seconds=3; }
rch_read_process() {
    if [ "$1" != "$rch_pgid" ]; then sleep .4; fi
    rch_real_read_process "$1"
}
''')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertLess(elapsed, 10, "per-member limits accumulated without a global limit")
        self.assertEqual(signals, "KILL\n")
        self.assert_empty()
        self.assertNotEqual(run[0].wait(timeout=10), 0)

    def test_complete_collection_retains_graceful_term(self):
        run = self.start_stable_witness()
        result, _, signals = self.cancel_with_probe('''
rch_read_process() { rch_real_read_process "$1"; }
''', resume_before_term=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(signals.startswith("TERM\n"), signals)
        self.assert_empty()
        self.assertNotEqual(run[0].wait(timeout=10), 0)

    def test_witness_revalidation_has_a_shared_deadline(self):
        run = self.start(
            f"echo $$ > {shlex.quote(str(self.ready))}; while :; do sleep 1; done")
        self.wait_ready(run[0])
        member = int(self.ready.read_text())
        setup = f"rch_read_record {shlex.quote(str(self.receipt))} 115 || exit $?; "
        observed = self.observe(setup + f'rch_read_process {member} || exit 90; '
                                'printf "%s" "$rch_observed_start"')
        self.assertEqual(observed.returncode, 0, observed.stderr)
        birth = int(observed.stdout)
        core = CORE.replace("rch_read_process() {", "rch_real_read_process() {")
        core += f'''
rch_read_process() {{ sleep 15; rch_real_read_process "$1"; }}
'''
        script = replace_protocol_source(PROTOCOL, CORE, core) + "\n" + setup + f'''
rch_witness_identity="$rch_boot:$rch_pgid:$rch_start"
rch_witnesses={member}:{birth}
rch_remote_witness_matches
'''
        started = time.monotonic()
        result = subprocess.run([SHELL, "-c", script], env=self.env,
                                capture_output=True, timeout=25)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertLess(time.monotonic() - started, 10)
        self.assertIsNone(run[0].poll(), "failed witness probe signalled the workload")
        self.assertEqual(self.cancel("kill").returncode, 0)

    def test_witness_fixture_requires_live_setup_and_never_retries_fault_results(self):
        from unittest.mock import patch

        run = self.start_stable_witness()
        native = self.observe_capture_fault
        calls = []

        def unavailable_once(body, **kwargs):
            calls.append(body)
            if len(calls) == 1:
                return subprocess.CompletedProcess([], 79, b'', b'RCH_FIXTURE_CENSUS_UNAVAILABLE\n')
            return native(body, **kwargs)

        fault = '''
rch_fixture_capture_output=123
rch_fixture_capture_status=0
rch_capture_group_witnesses
[ "$?" = 46 ] && [ -z "$rch_witnesses$rch_witness_identity" ] || exit 82
'''
        with patch.object(self, 'observe_capture_fault', side_effect=unavailable_once):
            self.assertEqual(self.observe_live_capture_fault(fault).returncode, 0)
        self.assertGreaterEqual(len(calls), 2)
        self.assertEqual((self.root / 'capture-exchanges').read_text().splitlines(), ['0'])
        for code in (80, 81, 82):
            with self.subTest(code=code):
                result = subprocess.CompletedProcess([], code, b'', b'identity/absence/fault failure')
                with patch.object(self, 'observe_capture_fault', return_value=result) as observer:
                    self.assertEqual(self.observe_live_capture_fault(fault).returncode, code)
                    self.assertEqual(observer.call_count, 1)
        unavailable = subprocess.CompletedProcess([], 79, b'', b'RCH_FIXTURE_CENSUS_UNAVAILABLE\n')
        with patch.object(self, 'observe_capture_fault', return_value=unavailable):
            with self.assertRaises(AssertionError):
                self.observe_live_capture_fault(fault, budget=.1)
        with patch.object(self, 'observe_capture_fault', side_effect=subprocess.TimeoutExpired('census', .1)):
            with self.assertRaises(AssertionError):
                self.observe_live_capture_fault(fault, budget=.1)
        self.assertIsNone(run[0].poll())
        self.assertEqual(self.cancel('kill').returncode, 0)

    def test_partial_and_malformed_collection_never_leaks_witnesses(self):
        run = self.start_stable_witness()
        for output, code in (("123:456", 7), ("", 0), ("123", 0),
                             ("123:0", 0), ("1:456", 0), ("123:456:789", 0)):
            with self.subTest(output=output, status=code):
                result = self.observe_live_capture_fault(f'''
rch_fixture_capture_output={shlex.quote(output)}
rch_fixture_capture_status={code}
rch_witnesses=stale; rch_witness_identity=stale
rch_capture_group_witnesses
[ "$?" = 46 ] && [ -z "$rch_witnesses$rch_witness_identity" ] || exit 82
''')
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIsNone(run[0].poll())
        self.assertEqual((self.root / "capture-exchanges").read_text().splitlines(),
                         ['7', '0', '0', '0', '0', '0'])
        self.assertEqual(self.cancel("kill").returncode, 0)

    def test_collection_failure_does_not_bypass_live_birth_check(self):
        run = self.start(self.blocking_payload())
        self.wait_ready(run[0])
        # Model a changed identity between collection and the signal boundary.
        # Even the immediate-KILL fallback must refuse this still-live group.
        result = self.observe(f'''
rch_capture_group_witnesses() {{ rch_start=$((rch_start + 1)); return 46; }}
rch_remote_cancel {shlex.quote(str(self.receipt))} 115 term
''')
        self.assertEqual(result.returncode, 43, result.stderr)
        self.assertIsNone(run[0].poll())
        self.assertEqual(self.cancel("kill").returncode, 0)

    def test_bounded_witness_match_preserves_birth_and_exchange_fences(self):
        run = self.start_stable_witness()
        result = self.observe_capture_fault(f'''
rch_read_record {shlex.quote(str(self.receipt))} 115 || exit 80
rch_group_state; [ "$?" = 1 ] || exit 81
rch_capture_group_witnesses || exit 82
rch_remote_witness_matches || exit 83
rch_witnesses="$rch_pgid:$((rch_start + 1))"
if rch_remote_witness_matches; then exit 84; fi
rch_fixture_capture_output=RCH_WITNESS_MATCH_V1
rch_fixture_capture_status=7
if rch_remote_witness_matches; then exit 85; fi
rch_fixture_capture_output='RCH_WITNESS_MATCH_V1 contaminated'
rch_fixture_capture_status=0
if rch_remote_witness_matches; then exit 86; fi
rch_witness_identity=stale
rch_fixture_capture_status=87
if rch_remote_witness_matches; then exit 88; fi
''')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.root / "capture-exchanges").read_text().splitlines(), ['7', '0'])
        self.assertIsNone(run[0].poll())
        self.assertEqual(self.cancel("kill").returncode, 0)

    def pending_admission_protocol(self, unavailable=2):
        # Only the pre-payload observation is faulted. Identity, private gate,
        # actual payload and cleanup use the production implementation. The
        # hosted Darwin case retained a live leader and a transient ?<E helper
        # in its group; that uncertain census must not grant execution.
        self.env["RCH_TEST_ADMISSION_TRACE"] = str(self.root / "admission-polls")
        self.env["RCH_TEST_ADMISSION_AVAILABLE"] = str(self.root / "census-available")
        self.env["RCH_TEST_ADMISSION_ELAPSED"] = str(self.root / "elapsed")
        self.env["RCH_TEST_ADMISSION_STATE"] = str(unavailable)
        needle = "rch_group_state() {\n"
        fault = replace_protocol_source(PROTOCOL, needle, needle + '''
    if [ "${__sl_admitted-}" = 0 ] && [ "${__sl_reason-}" = setup ] &&
        [ ! -f "$RCH_TEST_ADMISSION_AVAILABLE" ]; then
        printf 'observed\\n' >> "$RCH_TEST_ADMISSION_TRACE" || return 2
        return "$RCH_TEST_ADMISSION_STATE"
    fi
''')
        clock = "rch_scope_launch_clock() {"
        fault = replace_protocol_source(fault, clock, "rch_fixture_admission_real_clock() {")
        boundary = "rch_scope_launch_supervise() {"
        return replace_protocol_source(fault, boundary, '''
rch_scope_launch_clock() {
    rch_fixture_admission_real_clock || return $?
    if [ "${__sl_admitted-}" = 0 ] && [ "${__sl_reason-}" = setup ] &&
        [ -n "${__sl_setup_started-}" ] && [ -f "$RCH_TEST_ADMISSION_ELAPSED" ]; then
        rch_fixture_elapsed=$(cat "$RCH_TEST_ADMISSION_ELAPSED") || return 1
        rch_launch_now=$((__sl_setup_started + rch_fixture_elapsed))
    fi
}
''' + boundary)

    def wait_pending_admission(self, run):
        trace = self.root / "admission-polls"
        until = time.monotonic() + 15
        while not trace.exists() or len(trace.read_text().splitlines()) < 2:
            self.assertIsNone(run[0].poll(), self.contents(run[2]).decode(errors="replace"))
            self.assertLess(time.monotonic(), until, "pending census did not reobserve")
            time.sleep(.02)
        self.assertTrue(self.receipt.exists())
        self.assertFalse(self.ready.exists(), "payload ran without an affirmative census")
        self.assertFalse(Path(str(self.receipt) + ".supervisor.v1/go").exists())
        self.assertEqual(self.contents(run[1]), b"")

    def test_transient_admission_uncertainty_waits_without_grant_or_workload_replay(self):
        protocol = self.pending_admission_protocol()
        calls = self.root / "calls"
        payload = f"printf 'once\\n' >> {shlex.quote(str(calls))}; " + self.blocking_payload()
        run = self.start(payload, protocol=protocol)
        self.wait_pending_admission(run)
        receipt = self.receipt.read_bytes()
        self.assertFalse(calls.exists())
        (self.root / "census-available").touch()
        self.wait_ready(run[0])
        self.assertEqual(self.receipt.read_bytes(), receipt)
        self.assertEqual(calls.read_bytes(), b"once\n")
        self.release.touch()
        self.finish(run)
        self.assertEqual(calls.read_bytes(), b"once\n")
        self.assert_empty()

    def test_persistent_admission_uncertainty_keeps_original_setup_deadline(self):
        run = self.start(self.blocking_payload(), protocol=self.pending_admission_protocol())
        self.wait_pending_admission(run)
        # Advance only the observer's clock to the existing 6000-centisecond
        # deadline. No sleep-budget increase or fake identity/death observation.
        (self.root / "elapsed").write_text("6000")
        out, err = self.finish(run, 255)
        self.assertEqual(out, b"")
        self.assertIn(b"RCH_SCOPED_COMPLETION_UNCONFIRMED", err)
        self.assertFalse(self.ready.exists())
        self.assertFalse(Path(str(self.receipt) + ".supervisor.v1/go").exists())
        self.assert_empty()

    def test_expired_pending_admission_cannot_grant_after_census_recovers(self):
        run = self.start(self.blocking_payload(), protocol=self.pending_admission_protocol())
        self.wait_pending_admission(run)
        (self.root / "elapsed").write_text("6000")
        (self.root / "census-available").touch()
        out, err = self.finish(run, 255)
        self.assertEqual(out, b"")
        self.assertIn(b"RCH_SCOPED_COMPLETION_UNCONFIRMED", err)
        self.assertFalse(self.ready.exists())
        self.assertFalse(Path(str(self.receipt) + ".supervisor.v1/go").exists())
        self.assert_empty()

    def test_pending_admission_census_remains_cancellable_without_payload(self):
        run = self.start(self.blocking_payload(), protocol=self.pending_admission_protocol())
        self.wait_pending_admission(run)
        run[0].send_signal(signal.SIGTERM)
        out, _ = self.finish(run, 143)
        self.assertEqual(out, b"")
        self.assertFalse(self.ready.exists())
        self.assertFalse(Path(str(self.receipt) + ".supervisor.v1/go").exists())
        self.assert_empty()

    def test_pre_admission_absent_or_invalid_census_is_not_a_retryable_wait(self):
        # A verified live direct child cannot be reconciled with an empty group
        # or an unknown result code. Only the defined unavailable status waits.
        for status in (0, 7):
            with self.subTest(status=status):
                protocol = self.pending_admission_protocol(unavailable=status)
                run = self.start(self.blocking_payload(), protocol=protocol)
                out, err = self.finish(run, 255)
                self.assertEqual(out, b"")
                self.assertIn(b"RCH_SCOPED_COMPLETION_UNCONFIRMED", err)
                self.assertFalse(self.ready.exists())
                self.assertFalse(Path(str(self.receipt) + ".supervisor.v1/go").exists())
                self.assert_empty()
                # Preserve the refused record/control tree before the next
                # independent attempt; do not pretend it is reusable admission.
                self.receipt.rename(self.root / f"retained-refusal-{status}")
                control = Path(str(self.receipt) + ".supervisor.v1")
                if control.exists():
                    control.rename(self.root / f"retained-control-{status}")

    def test_duplicate_admission_cannot_replace_live_receipt(self):
        first = self.start(self.blocking_payload())
        self.wait_ready(first[0])
        receipt = self.receipt.read_bytes()
        second = self.start("printf DUPLICATE")
        out, err = self.finish(second, 255)
        self.assertEqual(out, b"")
        self.assertIn(b"RCH_SCOPED_LAUNCH_ALREADY_OWNED", err)
        self.assertEqual(self.receipt.read_bytes(), receipt)
        self.assertIsNone(first[0].poll())
        self.release.touch()
        self.finish(first)
        self.assert_empty()

    def test_inherited_descriptor_and_closed_stdin(self):
        authority = self.root / "authority"
        authority.write_bytes(b"owned descriptor")
        prefix = f"exec 4<{shlex.quote(str(authority))}; exec 0<&-"
        code = ('import errno, os; '
                'print(os.read(4, 100).decode()); '
                'os.fstat(0)')
        out, err = self.finish(self.start("python3 -I -c " + shlex.quote(code), prefix=prefix), 1)
        self.assertEqual(out, b"owned descriptor\n")
        self.assertIn(b"Bad file descriptor", err)
        self.assert_empty()

    def test_all_borrowable_fds_occupied_refuses_before_payload(self):
        prefix = "; ".join(f"exec {fd}</dev/null" for fd in range(4, 10))
        out, err = self.finish(self.start("printf MUST_NOT_RUN", prefix=prefix), 125)
        self.assertEqual(out, b"")
        self.assertIn(b"IDENTITY_UNAVAILABLE", err)
        self.assertFalse(self.receipt.exists())

    def test_child_refusal_before_record_is_retryable_setup_failure(self):
        # Explicit setup failure, before any record or admission gate. Neither
        # the requested command nor an unconfirmed-execution verdict is valid.
        needle = "rch_scope_launch_child() {\n"
        self.assertEqual(PROTOCOL.count(needle), 1)
        refused = replace_protocol_source(PROTOCOL, needle, needle + "    exit 125\n")
        out, err = self.finish(self.start("printf MUST_NOT_RUN", protocol=refused), 125)
        self.assertEqual(out, b"")
        self.assertIn(b"IDENTITY_UNAVAILABLE", err)
        self.assertNotIn(b"COMPLETION_UNCONFIRMED", err)
        self.assertFalse(self.receipt.exists())
        self.assertFalse(Path(str(self.receipt) + ".supervisor.v1/go").exists())

    def test_fast_result_disarms_long_watchdog(self):
        started = time.monotonic()
        self.finish(self.start("exit 7", seconds=120), 7)
        self.assertLess(time.monotonic() - started, 10)
        self.assert_empty()

    def test_corrupted_receipt_cannot_redirect_owned_cleanup(self):
        run = self.start(self.blocking_payload())
        self.wait_ready(run[0])
        original = self.root / "original-receipt"
        original.write_bytes(self.receipt.read_bytes())
        self.receipt.write_bytes(b"corrupted receipt\n")
        self.release.touch()
        _, err = self.finish(run, 255)
        self.assertIn(b"RCH_SCOPED_COMPLETION_UNCONFIRMED", err)
        self.assertIn(b"cleanup=0,record=42", err)
        result = self.observe(f"rch_read_record {shlex.quote(str(original))} 115 || exit $?; rch_group_state")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.receipt.read_bytes(), b"corrupted receipt\n")

    def test_invalid_command_result_cannot_publish_success(self):
        run = self.start(self.blocking_payload())
        self.wait_ready(run[0])
        result = Path(str(self.receipt) + ".supervisor.v1/result")
        result.write_bytes(b"not an authenticated command result\n")
        result.chmod(0o600)
        self.finish(run, 255)
        self.assert_empty()

    def test_unavailable_process_census_cannot_grant_live_child_admission(self):
        self.env["RCH_TEST_PAYLOAD_READY"] = str(self.ready)
        observed = self.root / "unavailable-admission"
        self.env["RCH_TEST_CENSUS_OBSERVED"] = str(observed)
        needle = "rch_group_state() {\n"
        self.assertEqual(PROTOCOL.count(needle), 1)
        # Preserve the fork's requirement for a conclusive owned-group census.
        # A live child and a valid receipt alone cannot open the payload gate.
        # Keep cleanup on its real observation path after admission ends.
        fault = replace_protocol_source(PROTOCOL,
            needle, needle + '''
    if [ "${__sl_admitted-}" = 0 ] && [ "${__sl_reason-}" = setup ] &&
        [ ! -f "$RCH_TEST_PAYLOAD_READY" ]; then
        : > "$RCH_TEST_CENSUS_OBSERVED"
        return 2
    fi
''')
        launch = (SOURCE / "remote_scoped_launch.sh").read_text()
        adapted = launch.replace("rch_scope_launch_clock() {", "rch_fixture_live_child_clock() {") + '''
rch_scope_launch_clock() {
    rch_fixture_live_child_clock || return 1
    if [ "${__sl_admitted-}" = 0 ] && [ "${__sl_reason-}" = setup ] &&
        [ -f "$RCH_TEST_CENSUS_OBSERVED" ]; then
        rch_launch_now=$__sl_setup_deadline
    fi
}
'''
        fault = replace_protocol_source(fault, launch, adapted)
        payload = f"printf ready > {shlex.quote(str(self.ready))}; exit 7"
        out, err = self.finish(self.start(payload, protocol=fault), 255)
        self.assertTrue(observed.exists())
        self.assertFalse(self.ready.exists())
        self.assertFalse(Path(str(self.receipt) + ".supervisor.v1/go").exists())
        self.assertEqual(out, b"")
        self.assertIn(b"RCH_SCOPED_COMPLETION_UNCONFIRMED", err)
        self.assert_empty()

    @unittest.skipUnless(sys.platform.startswith("linux"), "Linux process census budget")
    def test_slow_real_process_census_preserves_completion_and_stops_background_work(self):
        real_ps = shutil.which("ps", path=self.env.get("PATH"))
        self.assertIsNotNone(real_ps)
        binaries = self.root / "slow-ps"
        binaries.mkdir()
        trace = self.root / "census-trace"
        order = self.root / "cleanup-order"
        ps = binaries / "ps"
        ps.write_text(f"#!{sys.executable}\n" + f'''
import os, sys, time
if "-e" in sys.argv:
    with open({str(trace)!r}, "a") as output:
        output.write("leader census\\n")
    with open({str(order)!r}, "a") as output:
        output.write("leader census\\n")
    time.sleep(1.25)
os.execv({real_ps!r}, ["ps", *sys.argv[1:]])
''')
        ps.chmod(0o700)
        self.env["PATH"] = f"{binaries}:{self.env.get('PATH', os.defpath)}"
        late = self.root / "late-write"
        signal_needle = '    kill -"$1" -"$rch_pgid" 2>/dev/null || :\n'
        self.assertEqual(PROTOCOL.count(quote_protocol_source(signal_needle)), 1)
        protocol = replace_protocol_source(PROTOCOL,
            signal_needle,
            signal_needle + '    [ "$1" != KILL ] || printf "authorized KILL\\n" >> '
            + shlex.quote(str(order)) + '\n')
        payload = (f"(sleep 5; printf leaked > {shlex.quote(str(late))}) & "
                   "printf result; printf diagnostic >&2; "
                   f"printf 'payload complete\\n' >> {shlex.quote(str(order))}; exit 7")
        out, err = self.finish(self.start(payload, protocol=protocol), 7)
        self.assertEqual((out, err), (b"result", b"diagnostic"))
        self.assertGreaterEqual(len(trace.read_text().splitlines()), 2)
        events = order.read_text().splitlines()
        completed = events.index("payload complete")
        killed = events.index("authorized KILL")
        self.assertGreater(completed, 0, "admission must observe the owned group")
        self.assertEqual(killed, completed + 1, "cleanup must signal before its census")
        self.assertIn("leader census", events[killed + 1:], "completion requires a post-KILL census")
        self.assertEqual(events.count("leader census"), len(trace.read_text().splitlines()))
        self.assertFalse(late.exists())
        self.assert_empty()

    def test_post_kill_incomplete_census_requires_later_complete_observation(self):
        killed = self.root / "owned-kill"
        retried = self.root / "census-retried"
        self.env["RCH_TEST_KILLED"] = str(killed)
        self.env["RCH_TEST_RETRIED"] = str(retried)
        needle = "rch_group_state() {\n"
        signal_needle = '    kill -"$1" -"$rch_pgid" 2>/dev/null || :\n'
        self.assertEqual(PROTOCOL.count(needle), 1)
        self.assertEqual(PROTOCOL.count(quote_protocol_source(signal_needle)), 1)
        # Inject one unavailable observation after the real authenticated KILL.
        # No process result or identity is faked; the next census must prove
        # absence using the kernel, as does the independent assertion below.
        fault = replace_protocol_source(PROTOCOL, needle, needle + '''    if [ -f "$RCH_TEST_KILLED" ] && [ ! -f "$RCH_TEST_RETRIED" ]; then
        printf retried > "$RCH_TEST_RETRIED"
        return 2
    fi
''')
        fault = replace_protocol_source(fault, signal_needle,
                                        signal_needle + '    [ "$1" != KILL ] || printf killed > "$RCH_TEST_KILLED"\n')
        _, err = self.finish(self.start("exit 7", protocol=fault), 255)
        self.assertIn(b"RCH_SCOPED_COMPLETION_UNCONFIRMED", err)
        self.assertTrue(killed.exists())
        self.assertTrue(retried.exists())
        # The first call keeps its inconclusive result. A new native recovery
        # can independently prove the recorded group's terminal state.
        self.assertEqual(self.cancel("kill").returncode, 0)
        self.assert_empty()

    def test_post_admission_census_loss_retains_uncertainty(self):
        loss = self.root / "census-unavailable"
        self.env["RCH_TEST_CENSUS_LOSS"] = str(loss)
        # Explicit failure AFTER native launch and admission. No fake positive
        # identity/death evidence is supplied. Fresh recovery uses real census.
        needle = "rch_group_state() {\n"
        self.assertEqual(PROTOCOL.count(needle), 1)
        fault = replace_protocol_source(PROTOCOL, needle, needle + '    [ ! -f "$RCH_TEST_CENSUS_LOSS" ] || return 2\n')
        run = self.start(self.blocking_payload(), protocol=fault)
        self.wait_ready(run[0])
        loss.touch()
        self.release.touch()
        _, err = self.finish(run, 255)
        self.assertIn(b"RCH_SCOPED_COMPLETION_UNCONFIRMED", err)
        self.assertIn(b"admitted=1,cleanup=44,record=0", err)
        self.assert_empty()
        self.assertEqual(self.cancel("kill").returncode, 0)

    def test_full_diagnostic_pipe_cannot_prevent_deadline_cleanup(self):
        read_end, write_end = os.pipe()
        try:
            os.set_blocking(write_end, False)
            while True:
                try:
                    os.write(write_end, b"x" * 4096)
                except BlockingIOError:
                    break
            os.set_blocking(write_end, True)
            run = self.start(self.blocking_payload(), seconds=2, diagnostic=write_end)
            self.wait_ready(run[0])
            started = time.monotonic()
            self.finish(run, 137)
            self.assertLess(time.monotonic() - started, 10)
            # The consumer deliberately never read a byte from the full pipe.
            self.assert_empty()
        finally:
            os.close(write_end)
            os.close(read_end)

    def test_closed_stderr_stays_closed_in_the_payload(self):
        code = "import os\ntry:\n os.fstat(2)\nexcept OSError:\n print('closed')\nelse:\n raise SystemExit(9)"
        out, err = self.finish(self.start("python3 -I -c " + shlex.quote(code), prefix="exec 2>&-"))
        self.assertEqual(out, b"closed\n")
        self.assertEqual(err, b"")
        self.assert_empty()


class DarwinPrimitives(unittest.TestCase):
    def run_adapter(self, body, data=None, boot_probe=None, env=None):
        source = (SOURCE / "wkr_locate.sh").read_text() + "\n"
        source += CORE.replace("rch_control_capture() {", "rch_native_control_capture() {")
        source += (SOURCE / "remote_scoped_launch.sh").read_text()
        if boot_probe is not None:
            # Replace only the external sysctl executable. The production
            # capture, boot parser and recovery decision remain unchanged.
            self.assertEqual(source.count("/usr/sbin/sysctl"), 1)
            source = source.replace("/usr/sbin/sysctl", shlex.quote(str(boot_probe)))
        # Exercise these real portable syscalls without pretending Linux has
        # libproc/BSD stat. Native lifecycle selection is tested separately.
        source += ("\nuname() { printf 'Darwin\\n'; }\n"
                   # Keep the real host's file metadata for bounded capture;
                   # only the launch syscall adapter is selected as Darwin.
                   "rch_control_capture() ( unset -f uname; rch_native_control_capture \"$@\"; )\n"
                   + body)
        return subprocess.run([SHELL, "-c", source], input=data, env=env,
                              capture_output=True, start_new_session=True, timeout=10)

    def test_native_darwin_unknown_state_is_scoped_to_the_target_group(self):
        # macOS artifact13127873747 contained a valid unrelated `?<` row:
        # pid28119/group965 invalidated live group27856 and aborted admission.
        # Apple ps/tasks.c defines H and ? in mach_state_table. These are not
        # malformed records. An unknown TARGET state must remain unknown;
        # no parser result here grants signal authority or replays a workload.
        cases = (
            ('unrelated unknown, live target', '42 42 S<\n51 965 ?<', 1, True),
            ('unrelated unknown, empty target', '51 965 ?<', 0, True),
            ('unrelated unknown, zombie target', '42 42 Z\n51 965 ?<', 0, True),
            ('halted target is not terminal', '42 42 H', 1, True),
            ('unknown target cannot prove absence', '42 42 ?<', 2, True),
            ('live member cannot hide unknown target', '42 42 S\n43 42 ?', 2, True),
            ('zombie cannot hide unknown target', '42 42 Z\n43 42 ?', 2, True),
            ('ordinary live target', '42 42 R+', 1, True),
            ('ordinary empty target', '51 965 S', 0, True),
            ('malformed unrelated state', '51 965 !', 2, True),
            ('future unsupported state', '51 965 Q', 2, True),
            ('unknown state with invalid suffix', '51 965 ?!', 2, True),
            ('malformed pid', 'invalid 965 ?', 2, True),
            ('malformed group', '51 invalid ?', 2, True),
            ('missing field', '51 965', 2, True),
            ('extra field', '51 965 ? extra', 2, True),
            ('duplicate pid', '51 965 S\n51 965 ?', 2, True),
            ('missing observer', '51 965 ?', 2, False),
        )
        for name, rows, expected, observer in cases:
            with self.subTest(name=name):
                observed = 'printf "%s 4241 S\\n" "$$"' if observer else ':'
                result = self.run_adapter(f'''
rch_pgid=42
rch_scope_bound=0
rch_observation_budget() {{ rch_observation_seconds=1; }}
rch_control_capture() {{
    [ "$#" = 4 ] && [ "$1:$2:$3:$4" = '1s:ps:-axo:pid=,pgid=,stat=' ] || return 125
    {observed}
    printf '%s\\n' {shlex.quote(rows)}
}}
rch_group_state
''')
                self.assertEqual(result.returncode, expected, result.stderr)
                self.assertEqual(result.stdout, b'')

    def site_environment(self):
        # A real isolated venv, not a fake python executable. -I still loads
        # its .pth hooks; every RCH-owned helper must also request -S.
        temporary = tempfile.TemporaryDirectory(prefix="rch-site-hook-")
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name)
        virtual = root / "venv"
        venv.EnvBuilder(with_pip=False, symlinks=True).create(virtual)
        python = virtual / "bin/python3"
        site = Path(subprocess.check_output(
            [str(python), "-I", "-c", "import sysconfig; print(sysconfig.get_path('purelib'))"],
            text=True, timeout=10).strip())
        marker = root / "site-ran"
        (site / "rch_fixture_site_hook.py").write_text(
            f"with open({str(marker)!r}, 'a') as out: out.write('site loaded\\n')\n"
            "raise SystemExit(91)\n")
        (site / "rch_fixture.pth").write_text("import rch_fixture_site_hook\n")
        binaries = root / "bin"
        binaries.mkdir()
        for tool in ("awk", "cat", "cmp", "id", "mkdir", "mkfifo", "mktemp",
                     "mv", "ps", "rm", "rmdir", "sh", "sleep", "stat", "tr", "uname", "wc"):
            resolved = shutil.which(tool)
            if resolved:
                (binaries / tool).symlink_to(resolved)
        env = dict(os.environ, PATH=f"{virtual / 'bin'}:{binaries}", TMPDIR=str(root))
        baseline = subprocess.run(["python3", "-I", "-c", "pass"], env=env,
                                  capture_output=True, timeout=10)
        self.assertNotEqual(baseline.returncode, 0)
        self.assertEqual(marker.read_text(), "site loaded\n")
        return env, marker

    def test_control_monitor_does_not_load_site_hooks(self):
        env, marker = self.site_environment()
        result = self.run_adapter("rch_control_capture 1s /bin/sh -c 'printf observed'", env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, b"observed")
        self.assertEqual(marker.read_text(), "site loaded\n")

    def test_darwin_lifecycle_helpers_do_not_load_site_hooks(self):
        env, marker = self.site_environment()
        child = subprocess.Popen(["/bin/sh", "-c", "exit 0"])
        child.wait(timeout=5)
        result = self.run_adapter(f'''
rch_scope_launch_fds || exit 1
rch_scope_launch_clock || exit 2
rch_darwin_process() {{ return 1; }}
rch_scope_launch_process {child.pid}
[ "$?" = 1 ] || exit 3
rch_scope_launch_exec /bin/sh -c 'printf launched' &
wait "$!" || exit 4
''', env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, b"launched")
        result = self.run_adapter(
            "rch_scope_bound=0; rch_pgid=$$; rch_scope_launch_kill_self", env=env)
        self.assertEqual(result.returncode, -signal.SIGKILL, result.stderr)
        self.assertEqual(marker.read_text(), "site loaded\n")

    def test_session_exec_does_not_change_payload_python_startup(self):
        env, marker = self.site_environment()
        result = self.run_adapter(
            "rch_scope_launch_exec python3 -I -c 'pass' & wait \"$!\"", env=env)
        # The helper ignores site, but the requested payload must NOT: its
        # original argv/environment still select the failing Python site hook.
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(marker.read_text(), "site loaded\nsite loaded\n")

    def boot_observation(self, provider, body):
        with tempfile.TemporaryDirectory(prefix="rch-boot-probe-") as directory:
            probe = Path(directory) / "sysctl"
            probe.write_text("#!/bin/sh\n" + provider)
            probe.chmod(0o700)
            return self.run_adapter(body, boot_probe=probe)

    def test_failed_boot_probe_cannot_retire_execution(self):
        result = self.boot_observation(
            "printf '%s\\n' '13572468-1234-4ABC-8DEF-135724681357'; exit 7\n",
            r'''
rch_identified=1
rch_boot=24681357-1234-4abc-8def-246813572468
rch_recovery_boot_state
[ "$?" = 2 ] || exit 1
''')
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_boot_probe_preserves_same_and_confirmed_previous_boot(self):
        result = self.boot_observation(
            "printf '%s\\n' '13572468-1234-4ABC-8DEF-135724681357'\n",
            r'''
rch_identified=1
rch_boot=13572468-1234-4abc-8def-135724681357
rch_recovery_boot_state
[ "$?" = 0 ] || exit 1
rch_boot=24681357-1234-4abc-8def-246813572468
rch_recovery_boot_state
[ "$?" = 1 ] || exit 2
''')
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_boot_discontinuity_requires_two_successful_probes(self):
        result = self.boot_observation(r'''
printf '%s\n' '13572468-1234-4abc-8def-135724681357'
if [ -f "$0.seen" ]; then exit 7; fi
: > "$0.seen"
''', r'''
rch_identified=1
rch_boot=24681357-1234-4abc-8def-246813572468
rch_recovery_boot_state
[ "$?" = 2 ] || exit 1
''')
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_changing_boot_probe_is_not_confirmed_discontinuity(self):
        result = self.boot_observation(r'''
if [ -f "$0.seen" ]; then
    printf '%s\n' 'abcdef01-1234-4abc-8def-abcdefabcdef'
else
    printf '%s\n' '13572468-1234-4abc-8def-135724681357'
    : > "$0.seen"
fi
''', r'''
rch_identified=1
rch_boot=24681357-1234-4abc-8def-246813572468
rch_recovery_boot_state
[ "$?" = 2 ] || exit 1
''')
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_stalled_boot_probe_is_bounded_and_cannot_retire_execution(self):
        started = time.monotonic()
        result = self.boot_observation(
            "printf '%s\\n' '13572468-1234-4abc-8def-135724681357'; sleep 6\n",
            r'''
# Production's budget grows with load; pin the bound this assertion checks.
rch_observation_budget() { rch_observation_seconds=3; }
rch_identified=1
rch_boot=24681357-1234-4abc-8def-246813572468
rch_recovery_boot_state
[ "$?" = 2 ] || exit 1
''')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertLess(time.monotonic() - started, 4)

    def test_invalid_boot_bytes_never_become_recovery_authority(self):
        for provider in (
            "printf '13572468-1234-4abc-8def-135724681357\\000\\n'\n",
            "printf '%s\\n' '13572468-1234-4abc-8def-135724681357'; printf warning >&2\n",
            "printf '%s\\n' '00000000-0000-0000-0000-000000000000'\n",
            "printf '%s\\n' '13572468-1234-4abc-8def-135724681357' 'extra'\n",
            "exit 0\n",
        ):
            with self.subTest(provider=provider):
                result = self.boot_observation(provider, r'''
rch_identified=1
rch_boot=24681357-1234-4abc-8def-246813572468
rch_recovery_boot_state
[ "$?" = 2 ] || exit 1
''')
                self.assertEqual(result.returncode, 0, result.stderr)

    def test_failed_boot_read_publishes_no_stdout(self):
        result = self.boot_observation(
            "printf '%s\\n' '13572468-1234-4abc-8def-135724681357'; exit 7\n",
            "rch_read_boot")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, b"")

    def test_reaped_process_is_absent_without_a_birth_witness(self):
        child = subprocess.Popen(["/bin/sh", "-c", "exit 0"])
        child.wait(timeout=5)
        result = self.run_adapter(f'''
rch_darwin_process() {{ return 1; }}
rch_scope_launch_process {child.pid}
[ "$?" = 1 ] || exit 1
[ -z "$rch_launch_birth$rch_launch_group" ] || exit 2
''')
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_live_process_without_birth_remains_unknown_and_unsignalled(self):
        child = subprocess.Popen(["/bin/sleep", "30"], start_new_session=True)
        try:
            result = self.run_adapter(f'''
rch_darwin_process() {{ return 1; }}
rch_launch_birth=stale
rch_launch_group=stale
rch_scope_launch_process {child.pid}
[ "$?" = 2 ] || exit 1
[ -z "$rch_launch_birth$rch_launch_group" ] || exit 2
''')
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIsNone(child.poll())
        finally:
            if child.poll() is None:
                child.kill()
            child.wait(timeout=5)

    def test_absence_probe_requires_exact_successful_evidence(self):
        for exchange in (
            "return 1",
            "printf 'RCH_PROCESS_ABSENT_V1:123'; return 7",
            "printf 'RCH_PROCESS_ABSENT_V1:456'",
            "printf 'RCH_PROCESS_ABSENT_V1:123\\nextra'",
            "printf ''",
        ):
            with self.subTest(exchange=exchange):
                result = self.run_adapter(f'''
rch_darwin_process() {{ return 1; }}
rch_control_capture() {{ {exchange}; }}
rch_scope_launch_process 123
[ "$?" = 2 ] || exit 1
''')
                self.assertEqual(result.returncode, 0, result.stderr)

    def test_invalid_pid_never_reaches_absence_probe(self):
        result = self.run_adapter(r'''
rch_darwin_process() { exit 90; }
rch_control_capture() { exit 91; }
for pid in 0 1 -1 invalid 2147483648; do
    rch_scope_launch_process "$pid"
    [ "$?" = 2 ] || exit 1
done
''')
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_fstat_preserves_occupied_slots_and_current_input(self):
        result = self.run_adapter(r'''
exec 4</dev/null 5>/dev/null
rch_scope_launch_save_input || exit 1
[ "$__sl_input" = 6 ] || exit 2
eval 'cat '"$__sl_input_redirect"' &'
wait "$!"
''', b"bytes\x00through pipe\xff")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, b"bytes\x00through pipe\xff")

    def test_fstat_observes_closed_input_and_stderr(self):
        result = self.run_adapter(r'''
exec 0<&- 2>&-
rch_scope_launch_save_input || exit 1
[ "$__sl_input_redirect" = '0<&-' ] || exit 2
if rch_scope_launch_fd_open 2; then exit 3; fi
''')
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_session_exec_keeps_child_pid_and_inherited_fd(self):
        result = self.run_adapter(r'''
exec 4</dev/null
rch_scope_launch_exec python3 -I -c 'import os; os.fstat(4); print(os.getpid(), os.getpgrp(), os.getsid(0))' &
child=$!
wait "$child" || exit 1
printf '%s\n' "$child"
''')
        self.assertEqual(result.returncode, 0, result.stderr)
        pid, group, session, child = map(int, result.stdout.split())
        self.assertEqual((pid, group, session), (child, child, child))

    def test_self_group_signal_refuses_an_unrelated_live_group(self):
        other = subprocess.Popen(["/bin/sleep", "20"], start_new_session=True)
        try:
            result = self.run_adapter(f"rch_scope_bound=0; rch_pgid={other.pid}; rch_scope_launch_kill_self")
            self.assertNotEqual(result.returncode, 0)
            self.assertIsNone(other.poll())
            result = self.run_adapter("rch_scope_bound=0; rch_pgid=$$; rch_scope_launch_kill_self")
            self.assertEqual(result.returncode, -signal.SIGKILL)
            self.assertIsNone(other.poll())
        finally:
            if other.poll() is None:
                other.kill()
            other.wait(timeout=5)

    def test_continuous_clock_is_positive_and_advances(self):
        result = self.run_adapter(r'''
rch_scope_launch_clock || exit 1
before=$rch_launch_now
sleep .1
rch_scope_launch_clock || exit 2
[ "$rch_launch_now" -gt "$before" ] || exit 3
''')
        self.assertEqual(result.returncode, 0, result.stderr)


if __name__ == "__main__":
    unittest.main()

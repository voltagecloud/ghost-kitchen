"""Local fixtures for the build/test worker protocol. No cloud credentials."""

import argparse
import contextlib
import base64
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

import buzz_job
import subagent
import worker

JOB = 'job-' + 'a' * 32
REPO = 'https://github.com/voltagecloud/ghost-kitchen'

# Emulates Bubblewrap's --json-status-fd protocol without namespaces. It does
# not isolate anything. Modes: denied (clone fails before child-pid), stall
# (hangs before child-pid), setup (mount setup fails after child-pid), leak (a
# detached process keeps the status fd open) and run. Read-only binds into the
# Cargo home are emulated with symlinks in a temporary Cargo home.
FAKE_BWRAP = """#!{python} -I
import json, os, subprocess, sys, tempfile
MODE = {mode!r}
args = sys.argv[1:]
options, command = args[:args.index('--')], args[args.index('--') + 1:]
env = {{options[i + 1]: options[i + 2] for i, o in enumerate(options) if o == '--setenv'}}
work = options[options.index('--bind') + 1]
cargo_home = tempfile.mkdtemp()
for i, option in enumerate(options):
    if option == '--ro-bind' and options[i + 2].startswith(env['CARGO_HOME'] + '/'):
        os.symlink(options[i + 1], os.path.join(cargo_home, os.path.basename(options[i + 2])))
env['CARGO_HOME'] = cargo_home
if '--json-status-fd' not in options:
    sys.exit(subprocess.run(command, cwd=work, env=env).returncode)
status = int(options[options.index('--json-status-fd') + 1])
if MODE == 'stall':
    subprocess.run(['sleep', '30'])
if MODE == 'denied':
    print('bwrap: No permissions to create new namespace', file=sys.stderr)
    sys.exit(1)
os.write(status, b'{{ "child-pid": 4242 }}\\n')
if MODE == 'setup':
    print("bwrap: Can't mount proc on /newroot/proc", file=sys.stderr)
    sys.exit(1)
if MODE == 'leak':
    holder = subprocess.Popen(['sleep', '30'], pass_fds=(status,), start_new_session=True,
                              stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    open(os.path.join(work, 'holder.pid'), 'w').write(str(holder.pid))
code = subprocess.run(command, cwd=work, env=env).returncode
code = 128 - code if code < 0 else code
os.write(status, json.dumps({{'exit-code': code}}).encode() + b'\\n')
sys.exit(code)
"""


class Storage:
    def __init__(self):
        self.records = {}

    def reserve(self, job, name, value):
        key = (job, name)
        if key in self.records:
            return False
        self.records[key] = value
        return True

    def read(self, job, name):
        return self.records.get((job, name))


class Claims:
    POOL = 'agent-worker'
    TASK_LABEL = 'voltage.cloud/worker-task'
    MAX_MINUTES = 120
    Refused = subagent.Refused

    def __init__(self):
        self.claim = None
        self.creates = 0
        self.uncertain = False
        self.reject = None
        self.on_create = None

    @staticmethod
    def claims_path(name=''):
        return f'claims/{name}'

    def api(self, method, path, body=None):
        if method == 'POST':
            self.creates += 1
            if self.uncertain:
                raise OSError('fixture acknowledgement missing')
            if self.reject:
                raise self.Refused('fixture rejected', self.reject)
            if self.on_create:
                self.on_create()
            self.claim = body
            self.claim['metadata']['uid'] = 'fixture-uid'
            return self.claim
        if self.claim is None:
            raise self.Refused('fixture absent', 404)
        assert path == self.claims_path(self.claim['metadata']['name'])
        if method == 'DELETE':
            assert body == {'preconditions': {'uid': 'fixture-uid'}}
            self.claim = None
            return None
        return self.claim


class Jobs(unittest.TestCase):
    def setUp(self):
        self.storage = Storage()
        self.addCleanup(patch.stopall)
        patch.object(buzz_job, 'reserve', self.storage.reserve).start()
        patch.object(buzz_job, 'record', self.storage.read).start()
        self.claims = Claims()
        self.revision = '1' * 40
        self.args = argparse.Namespace(id=JOB, repo=REPO, revision=self.revision,
                                       minutes=3, command=['--', 'make', 'test'])

    def test_submit_replay_cancel_and_missing_worker(self):
        self.assertEqual(buzz_job.submit(self.args, self.claims)['state'], 'submitted')
        self.assertEqual(buzz_job.submit(self.args, self.claims)['state'], 'pending')
        self.assertEqual(self.claims.creates, 1)
        with self.assertRaisesRegex(buzz_job.JobError, 'different submission'):
            buzz_job.submit(argparse.Namespace(**{**vars(self.args), 'minutes': 8}), self.claims)
        self.assertEqual(buzz_job.status(JOB, self.claims, cancel=True)['state'], 'cancel_requested')
        self.assertEqual(buzz_job.status(JOB, self.claims)['state'], 'canceled')
        self.assertEqual(buzz_job.submit(self.args, self.claims)['state'], 'canceled')
        self.assertEqual(self.claims.creates, 1)

    def test_retry_before_dispatch_recovers_from_registration_failure(self):
        self.args.wake_from = 'a' * 64
        with patch.object(buzz_job, 'current_wake_scope', return_value='fixture-scope'), \
                patch.object(buzz_job, 'submitting_turn', return_value='b' * 32):
            with patch.object(buzz_job, 'register_wake', side_effect=PermissionError):
                with self.assertRaisesRegex(buzz_job.JobError, 'retry with the same job ID'):
                    buzz_job.submit(self.args, self.claims)
            self.assertIsNotNone(self.storage.read(JOB, 'intent'))
            self.assertIsNone(self.storage.read(JOB, 'dispatching'))
            self.assertEqual(self.claims.creates, 0)
            self.assertEqual(buzz_job.submit(self.args, self.claims)['state'], 'submitted')
            self.assertEqual(self.claims.creates, 1)

    def bound_inbox(self, directory):
        return patch.dict(os.environ, {
            'BUZZ_JOB_WAKE_INBOX': directory,
            'BUZZ_ACP_AGENT_OWNER': 'fixture-owner',
            'BUZZ_ACP_BOUND_SESSION': 'fixture-thread',
        })

    def test_wake_from_must_name_an_event_of_the_active_turn(self):
        earlier, current = 'c' * 64, 'd' * 64
        with tempfile.TemporaryDirectory() as directory, self.bound_inbox(directory):
            turns = Path(directory) / 'turns'
            turns.mkdir()
            (turns / ('1' * 32)).write_text(json.dumps({'events': [earlier]}))
            (turns / ('1' * 32 + '.ended')).write_text('')
            (turns / ('2' * 32)).write_text(json.dumps({'events': [current]}))
            self.args.wake_from = earlier
            with self.assertRaisesRegex(buzz_job.JobError, 'current turn'):
                buzz_job.submit(self.args, self.claims)
            self.assertIsNone(self.storage.read(JOB, 'intent'))
            self.assertEqual(self.claims.creates, 0)

            self.args.wake_from = current
            self.assertEqual(buzz_job.submit(self.args, self.claims)['state'], 'submitted')
            self.assertEqual(self.storage.read(JOB, 'intent')['wake_turn'], '2' * 32)
            self.assertTrue((Path(directory) / (JOB + '.request')).is_file())

            # A retry from a later turn replays the recorded binding.
            (turns / ('2' * 32 + '.ended')).write_text('')
            self.assertEqual(buzz_job.submit(self.args, self.claims)['state'], 'pending')
            self.assertEqual(self.claims.creates, 1)

    def test_replay_after_dispatch_claim_does_not_register_a_retired_wake(self):
        with tempfile.TemporaryDirectory() as directory, self.bound_inbox(directory):
            self.args.wake_from = 'e' * 64
            with patch.object(buzz_job, 'submitting_turn', return_value='3' * 32):
                self.assertEqual(buzz_job.submit(self.args, self.claims)['state'], 'submitted')
            request = Path(directory) / (JOB + '.request')
            request.unlink()  # The harness retires a delivered wake's files.
            self.assertEqual(buzz_job.submit(self.args, self.claims)['state'], 'pending')
            self.assertFalse(request.exists())
            self.assertEqual(self.claims.creates, 1)

    def test_expired_wakes_do_not_count_toward_the_request_limit(self):
        with tempfile.TemporaryDirectory() as directory, self.bound_inbox(directory):
            path = Path(directory)
            stale = ['job-' + format(index, '032x') for index in range(64)]
            for job in stale:
                (path / (job + '.request')).write_text('1')
                (path / (job + '.expired')).write_text('')
            buzz_job.register_wake(JOB, time.time() + 600)
            self.assertTrue((path / (JOB + '.request')).is_file())
            self.assertFalse(any((path / (job + '.request')).exists() for job in stale))

    def test_ambiguous_creation_never_relaunches(self):
        self.claims.uncertain = True
        self.assertEqual(buzz_job.submit(self.args, self.claims)['state'], 'unknown')
        self.assertEqual(buzz_job.submit(self.args, self.claims)['state'], 'unknown')
        self.assertEqual(self.claims.creates, 1)

    def test_cancel_interleaved_with_claim_creation_is_reconciled(self):
        self.claims.on_create = lambda: self.assertEqual(
            buzz_job.status(JOB, self.claims, cancel=True)['state'], 'cancel_requested',
        )
        self.assertEqual(buzz_job.submit(self.args, self.claims)['state'], 'cancel_requested')
        self.assertIsNone(self.claims.claim)
        self.assertEqual(buzz_job.status(JOB, self.claims)['state'], 'canceled')

    def test_definitive_claim_refusal_is_durable(self):
        self.claims.reject = 429
        outcome = buzz_job.submit(self.args, self.claims)
        self.assertEqual(outcome['state'], 'unavailable')
        self.assertIn('HTTP 429', outcome['summary'])
        self.assertEqual(buzz_job.submit(self.args, self.claims), outcome)
        self.assertEqual(self.claims.creates, 1)

    def test_claim_encodes_command_verbatim(self):
        command = ['sh', '-c', 'echo $$ $(EXAMPLE)']
        claim = buzz_job.claim_for(JOB, REPO, self.revision, command, 3,
                                  self.claims.POOL, self.claims.TASK_LABEL)
        env = {item['name']: item['value'] for item in claim['spec']['env']}
        self.assertNotIn('$', env['BUZZ_WORKER_JOB_COMMAND'])
        self.assertEqual(buzz_job.Job(env, Path('/tmp')).command, command)

    def test_known_claim_lost_and_unauthorized_are_distinct(self):
        buzz_job.submit(self.args, self.claims)
        self.claims.claim = None
        self.assertEqual(buzz_job.status(JOB, self.claims)['state'], 'lost')
        with patch.object(self.claims, 'api', side_effect=subagent.Refused('fixture denial', 403)):
            with self.assertRaisesRegex(buzz_job.JobError, 'unauthorized'):
                buzz_job.status(JOB, self.claims)

    def test_build_requires_a_trusted_repo_and_pinned_revision(self):
        with self.assertRaisesRegex(buzz_job.JobError, 'trusted'):
            buzz_job.validate(JOB, 'https://github.com/other/buzz', self.revision, ['true'])
        with self.assertRaisesRegex(buzz_job.JobError, 'full lowercase'):
            buzz_job.validate(JOB, REPO, 'main', ['true'])

    def test_worker_result_and_wait_print_the_saved_result(self):
        found = {'pushed': True, 'branch': 'worker/task-commit'}
        for argv in (['result', 'task-commit'], ['wait', 'task-commit', '--timeout', '5']):
            with self.subTest(argv=argv), patch.object(subagent, 'result', return_value=found), \
                    patch('sys.stdout', new_callable=io.StringIO) as stdout:
                self.assertEqual(subagent.main(argv), 0)
                self.assertEqual(json.loads(stdout.getvalue()), found)

    def test_isolation_uses_a_fresh_mount_pid_and_network_namespace(self):
        argv = buzz_job.isolated_command(Path('/fixture/checkout'), ['true'],
                                         dependencies=(Path('/fixture/cargo/registry'),))
        self.assertIn('--unshare-all', argv)
        self.assertEqual(argv[1:3], ['--unshare-user', '--disable-userns'])
        self.assertNotIn('--share-net', argv)
        self.assertIn(['--ro-bind', '/fixture/cargo/registry', '/home/build/.cargo/registry'],
                      [argv[i:i + 3] for i in range(len(argv))])
        self.assertIn(['--setenv', 'CARGO_NET_OFFLINE', 'true'],
                      [argv[i:i + 3] for i in range(len(argv))])
        self.assertIn('--die-with-parent', argv)
        self.assertIn('/fixture/checkout', argv)
        self.assertNotIn('/home/agent', argv)
        self.assertNotIn('/etc', argv)
        alternatives = ['/etc/alternatives'] if Path('/etc/alternatives').is_dir() else []
        self.assertEqual([arg for arg in argv if arg.startswith('/etc')], alternatives * 2)
        if alternatives:
            self.assertIn(['--ro-bind', '/etc/alternatives', '/etc/alternatives'],
                          [argv[i:i + 3] for i in range(len(argv))])

    def test_wake_scope_binding_and_acknowledgement_survive_replay(self):
        with tempfile.TemporaryDirectory() as directory, patch.dict(os.environ, {
            'BUZZ_JOB_WAKE_INBOX': directory,
            'BUZZ_ACP_AGENT_OWNER': 'fixture-owner',
            'BUZZ_ACP_BOUND_SESSION': 'fixture-thread',
        }):
            scope = buzz_job.current_wake_scope()
            self.storage.reserve(JOB, 'intent', buzz_job.emit(
                JOB, 'reserved', revision=self.revision, wake_scope=scope, wake_from='a' * 64,
                wake_turn='b' * 32,
            ))
            completed = buzz_job.emit(JOB, 'passed', revision=self.revision, tested_revision=self.revision)
            self.storage.reserve(JOB, 'outcome', completed)
            self.assertEqual(buzz_job.status(JOB, self.claims, for_wake=True), completed)
            with patch.dict(os.environ, {'BUZZ_ACP_BOUND_SESSION': 'revoked-thread'}):
                with self.assertRaisesRegex(buzz_job.JobError, 'outside'):
                    buzz_job.status(JOB, self.claims, for_wake=True)
            with self.assertRaisesRegex(buzz_job.JobError, 'not submitted'):
                buzz_job.status('job-' + 'b' * 32, self.claims, for_wake=True)

            path = Path(directory)
            self.assertNotIn('wake_delivery', buzz_job.describe_wake_delivery(JOB, completed.copy()))
            (path / (JOB + '.expired')).write_text('')
            result = buzz_job.describe_wake_delivery(JOB, completed.copy())
            self.assertEqual(result['wake_delivery'], 'expired')
            self.assertIn('wake_next_step', result)
            (path / (JOB + '.expired')).unlink()
            (path / (JOB + '.enqueued')).write_text('a' * 64 + '\n')
            result = buzz_job.describe_wake_delivery(JOB, completed.copy())
            self.assertEqual(result['wake_delivery'], 'outcome_unknown')
            self.assertIn('wake_next_step', result)
            (path / (JOB + '.acknowledged')).write_text('a' * 64 + '\n')
            result = buzz_job.describe_wake_delivery(JOB, completed.copy())
            self.assertEqual(result['wake_delivery'], 'acknowledged')

    def test_real_checkout_command_and_replay_keep_output_local(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / 'source'
            worker.git('init', str(source))
            worker.git('-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.invalid',
                       '-c', 'commit.gpgsign=false', 'commit', '--allow-empty', '-m', 'fixture',
                       cwd=source)
            revision = worker.git('rev-parse', 'HEAD', cwd=source).stdout.strip()
            if not Path(buzz_job.ISOLATION_BINARY).is_file():
                self.skipTest('bubblewrap is unavailable')
            check = subprocess.run(buzz_job.isolated_command(root, ['true']),
                                   capture_output=True, timeout=5)
            if check.returncode and not os.environ.get('BUZZ_REQUIRE_ISOLATION_TEST'):
                self.skipTest('the test sandbox disallows nested namespaces')
            self.assertEqual(check.returncode, 0)
            nested = subprocess.run(buzz_job.isolated_command(root, ['unshare', '-U', '-r', 'true']),
                                    capture_output=True, timeout=5)
            self.assertNotIn(nested.returncode, (0, 127), 'a build cannot nest user namespaces')
            tools = subprocess.run(
                buzz_job.isolated_command(root, ['sh', '-c', 'cc --version && c++ --version '
                                                             '&& awk "BEGIN { exit 0 }"']),
                capture_output=True, timeout=5)
            self.assertEqual(tools.returncode, 0, tools.stderr)
            secret = root / 'controller-secret'
            secret.write_text('fixture-only')
            marker = root / 'work' / JOB / 'repo' / 'runs'
            command = ['sh', '-c',
                       'test -z "${BUZZ_PRIVATE_KEY:-}${GITHUB_TOKEN:-}" || exit 7; '
                       'test ! -e "$1" || exit 8; echo run >> runs; echo private-fixture-output',
                       'build', str(secret)]
            environment = {
                'PATH': os.environ['PATH'],
                'BUZZ_PRIVATE_KEY': 'fixture-key', 'GITHUB_TOKEN': 'fixture-token',
                'BUZZ_WORKER_TASK': JOB, 'BUZZ_WORKER_JOB_REPO': REPO,
                'BUZZ_WORKER_JOB_REVISION': revision,
                'BUZZ_WORKER_JOB_COMMAND': base64.b64encode(json.dumps(command).encode()).decode(),
                'BUZZ_WORKER_JOB_DEADLINE': str(int(time.time()) + 10),
            }

            def git(*args, cwd=None, env=None, timeout=600):
                return worker.git(*(str(source) if arg == REPO else arg for arg in args),
                                  cwd=cwd, env=env, timeout=timeout)

            job = buzz_job.Job(environment, root / 'work')
            job.checkout(git)
            self.storage.reserve(JOB, 'intent', buzz_job.emit(
                JOB, 'reserved', execution=buzz_job.execution_fingerprint(REPO, revision, command),
                shutdown=job.deadline + 120,
            ))
            with patch.object(buzz_job.heavy, 'acquire', return_value=contextlib.nullcontext()):
                outcome = job.run(environment, git, worker.run_runtime)
            self.assertEqual((outcome['state'], outcome['tested_revision'], outcome['exit_code']),
                             ('passed', revision, 0))
            self.assertNotIn('private-fixture-output', json.dumps(outcome))
            self.assertIn('private-fixture-output',
                          (root / 'work' / JOB / 'job.log').read_text())
            self.assertEqual(job.run(environment, git, worker.run_runtime), outcome)
            self.assertEqual(marker.read_text(), 'run\n')

    def test_worker_does_not_start_after_cancellation_while_queued(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory)
            claim = buzz_job.claim_for(JOB, REPO, self.revision, ['false'], 3,
                                      self.claims.POOL, self.claims.TASK_LABEL)
            env = {item['name']: item['value'] for item in claim['spec']['env']}
            job = buzz_job.Job(env, path)
            job.path.mkdir(parents=True)
            self.storage.reserve(JOB, 'intent', buzz_job.emit(
                JOB, 'reserved', execution=buzz_job.execution_fingerprint(REPO, self.revision, ['false']),
                shutdown=job.deadline + 120,
            ))

            def grant_after_cancel(*args, **kwargs):
                self.storage.reserve(JOB, 'cancel', buzz_job.emit(JOB, 'cancel_requested'))
                return contextlib.nullcontext()

            env['BUZZ_HEAVY_GATE'] = '127.0.0.1:7070'
            with patch.object(job, 'verify'), patch.object(buzz_job.heavy, 'acquire', grant_after_cancel):
                with patch.object(worker, 'run_runtime') as run:
                    self.assertEqual(job.run(env, worker.git, run)['state'], 'canceled')
                    run.assert_not_called()

    def test_gate_timeout_and_missing_executable_have_no_tested_revision(self):
        for state, command in [('timed_out', ['false']), ('unavailable', ['/missing-fixture'])]:
            with self.subTest(state=state), tempfile.TemporaryDirectory() as directory:
                self.storage.records.clear()
                claim = buzz_job.claim_for(JOB, REPO, self.revision, command, 3,
                                          self.claims.POOL, self.claims.TASK_LABEL)
                env = {item['name']: item['value'] for item in claim['spec']['env']}
                job = buzz_job.Job(env, Path(directory))
                job.path.mkdir(parents=True)
                self.storage.reserve(JOB, 'intent', buzz_job.emit(
                    JOB, 'reserved', execution=buzz_job.execution_fingerprint(REPO, self.revision, command),
                    shutdown=job.deadline + 120,
                ))
                if state == 'unavailable':
                    env['BUZZ_HEAVY_GATE'] = 'off'
                else:
                    env['BUZZ_HEAVY_GATE'] = '127.0.0.1:7070'
                env['BUZZ_JOB_EVENT_SOCKET'] = '/fixture/events.sock'
                with patch.object(job, 'verify'), patch.object(buzz_job.heavy, 'acquire', side_effect=TimeoutError), \
                        patch.object(buzz_job.heavy, 'enqueue') as enqueue:
                    with patch.object(buzz_job, 'ISOLATION_BINARY', '/missing-bubblewrap'):
                        outcome = job.run(env, worker.git, worker.run_runtime)
                self.assertEqual(outcome['state'], state)
                self.assertIsNone(outcome['tested_revision'])
                events = [call.args[1] for call in enqueue.call_args_list]
                if state == 'timed_out':
                    admission = events.pop(0)
                    self.assertEqual(admission['kind'], 'heavy_gate_admission')
                    self.assertEqual(admission['outcome'], 'timed_out')
                self.assertEqual(events, [dict(kind='runner_result', runner='worker',
                                               outcome='errored', duration_ms=0)])

    def run_fake(self, mode, command, stale_log=False, runner=worker.run_runtime, checkout=None,
                 event_socket=None, gate=None):
        """Run Job.run and worker.run_runtime with a fake Bubblewrap binary."""
        self.storage.records.clear()
        directory = Path(tempfile.mkdtemp())
        self.addCleanup(subprocess.run, ['rm', '-rf', str(directory)])
        fake = directory / 'bwrap'
        fake.write_text(FAKE_BWRAP.format(python=sys.executable, mode=mode))
        fake.chmod(0o755)
        claim = buzz_job.claim_for(JOB, REPO, self.revision, command, 3,
                                   self.claims.POOL, self.claims.TASK_LABEL)
        env = {item['name']: item['value'] for item in claim['spec']['env']}
        if event_socket:
            env['BUZZ_JOB_EVENT_SOCKET'] = event_socket
        if gate is not None:
            env['BUZZ_HEAVY_GATE'] = gate
        job = buzz_job.Job(env, directory / 'work')
        job.path.mkdir(parents=True)
        if checkout:
            checkout(job.path)
        if stale_log:
            (job.path.parent / 'job.log').write_text('stale')
        self.storage.reserve(JOB, 'intent', buzz_job.emit(
            JOB, 'reserved', execution=buzz_job.execution_fingerprint(REPO, self.revision, command),
            shutdown=job.deadline + 120,
        ))
        with patch.object(job, 'verify'), patch.object(buzz_job, 'ISOLATION_BINARY', str(fake)), \
                patch.object(buzz_job.heavy, 'acquire', return_value=contextlib.nullcontext()):
            outcome = job.run(env, worker.git, runner)
            if event_socket:
                self.assertEqual(job.run(env, worker.git, runner), outcome)
        self.assertLessEqual(len(json.dumps(outcome, separators=(',', ':'))), buzz_job.MAX_RECORD)
        self.assertEqual(self.storage.read(JOB, 'outcome'), outcome)
        return outcome, job.path.parent / 'job.log'

    def test_worker_runs_ungated_by_default_without_acquiring_heavy_slot(self):
        with patch.object(buzz_job.heavy, 'acquire', side_effect=AssertionError('should not acquire heavy gate')):
            outcome, _ = self.run_fake('run', ['sh', '-c', 'exit 0'])
        self.assertEqual((outcome['state'], outcome['exit_code']), ('passed', 0))

    def test_worker_events_exclude_job_details_and_skip_replay(self):
        def runner(command, path, timeout, **options):
            self.assertNotIn('BUZZ_JOB_EVENT_SOCKET', options['env'])
            return worker.run_runtime(command, path, timeout, **options)

        path = '/fixture/events.sock'
        with patch.object(buzz_job.heavy, 'enqueue') as enqueue:
            outcome, _ = self.run_fake('run', ['sh', '-c', 'echo private-output; exit 7', 'private-arg'],
                                       runner=runner, event_socket=path, gate='127.0.0.1:7070')
        self.assertEqual((outcome['state'], outcome['exit_code']), ('failed', 7))
        self.assertEqual([call.args[0] for call in enqueue.call_args_list], [path] * 3)
        admission, result, split = [call.args[1] for call in enqueue.call_args_list]
        self.assertEqual(admission, dict(kind='heavy_gate_admission', outcome='admitted',
                                         wait_ms=admission['wait_ms']))
        duration = result['duration_ms']
        self.assertGreater(duration, 0)
        self.assertEqual(result, dict(kind='runner_result', runner='worker', outcome='failed',
                                      duration_ms=duration))
        self.assertEqual(split, dict(kind='work_split', observed_ms=0, managed_ms=duration, idle_ms=0))

    def test_sandbox_launch_failure_is_not_a_test_failure(self):
        for mode in ('denied', 'setup'):
            with self.subTest(mode=mode):
                outcome, log = self.run_fake(mode, ['true'])
                self.assertEqual((outcome['state'], outcome['tested_revision'], outcome['exit_code']),
                                 ('unavailable', None, None))
                self.assertIn('bwrap:', log.read_text())
                self.assertEqual(outcome['log'], 'retained')

    def test_launched_command_exit_codes_are_reported(self):
        for command, state, code in [(['true'], 'passed', 0),
                                     (['sh', '-c', 'exit 3'], 'failed', 3),
                                     (['sh', '-c', 'exit 127'], 'failed', 127),
                                     (['sh', '-c', 'exit 126'], 'failed', 126)]:
            with self.subTest(command=command):
                outcome, _ = self.run_fake('run', command)
                self.assertEqual((outcome['state'], outcome['tested_revision'], outcome['exit_code']),
                                 (state, self.revision, code))

    def test_timeout_reports_a_tested_revision_only_after_launch(self):
        def runner(command, path, timeout, **options):
            return worker.run_runtime(command, path, 0.5, **options)

        for mode, tested in [('stall', None), ('run', self.revision)]:
            with self.subTest(mode=mode):
                outcome, _ = self.run_fake(mode, ['sleep', '30'], runner=runner)
                self.assertEqual((outcome['state'], outcome['tested_revision']), ('timed_out', tested))

    def test_status_fd_held_open_cannot_hang_the_worker(self):
        started = time.monotonic()
        outcome, log = self.run_fake('leak', ['true'])
        holder = int((log.parent / 'repo' / 'holder.pid').read_text())
        with contextlib.suppress(ProcessLookupError):
            os.kill(holder, 9)
        self.assertLess(time.monotonic() - started, 10)
        self.assertEqual(outcome['state'], 'passed')

    def test_outcome_records_log_retention(self):
        outcome, log = self.run_fake('run', ['sh', '-c', 'echo fixture-output; exit 3'])
        self.assertEqual(outcome['log'], 'retained')
        self.assertIn('job.log', outcome['next_step'])
        self.assertEqual(log.read_text(), 'fixture-output\n')
        outcome, log = self.run_fake('run', ['sh', '-c', 'head -c 40000 /dev/zero | tr "\\0" x; exit 1'])
        self.assertEqual(outcome['log'], 'truncated')
        self.assertIn('final output', outcome['next_step'])
        self.assertEqual(log.stat().st_size, worker.MAX_LOG)
        outcome, log = self.run_fake('run', ['false'], stale_log=True)
        self.assertEqual((outcome['state'], outcome['log']), ('failed', 'none'))
        self.assertNotIn('job.log', outcome['next_step'])
        self.assertEqual(log.read_text(), 'stale')
        outcome, _ = self.run_fake('run', ['true'])
        self.assertEqual((outcome['state'], outcome['log']), ('passed', 'retained'))

    def cargo_fixture(self, dependency):
        """Return a checkout writer for a locked crate with one git dependency."""
        if subprocess.run(['cargo', '-V'], capture_output=True).returncode:
            self.skipTest('cargo is unavailable')
        root = Path(tempfile.mkdtemp())
        self.addCleanup(subprocess.run, ['rm', '-rf', str(root)])
        source = root / 'dep'
        (source / 'src').mkdir(parents=True)
        (source / 'Cargo.toml').write_text(
            '[package]\nname = "fixture_dep"\nversion = "0.1.0"\nedition = "2021"\n')
        (source / 'src' / 'lib.rs').write_text('pub fn answer() -> u32 { 42 }\n')
        worker.git('init', str(source))
        worker.git('add', '-A', cwd=source)
        worker.git('-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.invalid',
                   '-c', 'commit.gpgsign=false', 'commit', '-m', 'fixture', cwd=source)
        app = root / 'app'
        (app / 'src').mkdir(parents=True)
        (app / 'Cargo.toml').write_text(
            '[package]\nname = "fixture_app"\nversion = "0.1.0"\nedition = "2021"\n\n'
            f'[dependencies]\nfixture_dep = {{ git = "file://{source}" }}\n')
        (app / 'src' / 'lib.rs').write_text(
            '#[test]\nfn uses_the_dependency() { assert_eq!(fixture_dep::answer(), 42); }\n')
        subprocess.run(['cargo', 'generate-lockfile'], cwd=app, check=True, capture_output=True,
                       env={**os.environ, 'CARGO_HOME': str(root / 'lock-home')})
        if dependency == 'missing':
            subprocess.run(['rm', '-rf', str(source)], check=True)

        def checkout(path):
            for name in ('Cargo.toml', 'Cargo.lock', 'src'):
                subprocess.run(['cp', '-R', str(app / name), str(path / name)], check=True)
        return checkout

    def test_a_cargo_job_builds_locked_dependencies_offline(self):
        outcome, log = self.run_fake('run', ['cargo', 'test', '--offline', '-q'],
                                     checkout=self.cargo_fixture('present'))
        self.assertEqual((outcome['state'], outcome['tested_revision'], outcome['exit_code']),
                         ('passed', self.revision, 0), log.read_text())
        self.assertIn('test result: ok. 1 passed', log.read_text())

    def test_a_dependency_fetch_failure_is_not_a_test_failure(self):
        outcome, log = self.run_fake('run', ['cargo', 'test'], checkout=self.cargo_fixture('missing'))
        self.assertEqual((outcome['state'], outcome['tested_revision'], outcome['exit_code']),
                         ('unavailable', None, None))
        self.assertIn('fetch', outcome['summary'])
        self.assertIn('fixture_dep', log.read_text())

    def test_runtime_timeout_is_distinct_from_exit_code(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory)
            self.assertEqual(worker.run_runtime(['sh', '-c', 'exit 124'], path, 5)[::2],
                             (124, 'exit'))
            self.assertEqual(worker.run_runtime(['sh', '-c', 'exec sleep 10'], path, 0.1)[::2],
                             (124, 'timeout'))


if __name__ == '__main__':
    unittest.main()

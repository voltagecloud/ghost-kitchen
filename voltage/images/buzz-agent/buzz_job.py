"""Build/test jobs for the existing worker pool. No model or relay key runs in the worker."""

import argparse
import base64
import contextlib
import datetime
import hashlib
import json
import os
import re
import stat
import subprocess
import tempfile
import time
from pathlib import Path

import heavy

JOB_ID = re.compile(r'job-[0-9a-f]{32}')
REVISION = re.compile(r'[0-9a-f]{40}')
TRUSTED_REPOSITORY = 'https://github.com/voltagecloud/ghost-kitchen'
MAX_RECORD = 8192
COMMAND_ENV = ('LANG', 'LC_ALL', 'TERM')
ISOLATION_BINARY = '/usr/bin/bwrap'
SANDBOX_CARGO_HOME = '/home/build/.cargo'
MAX_LAUNCH_STATUS = 4096


def isolated_command(path, command, status_fd=None, dependencies=()):
    # Mount image tools and the exact checkout. The controller's home, PID
    # namespace, network and service credentials stay outside the child.
    # Prefetched Cargo dependencies are mounted read-only; Cargo stays offline.
    # The command cannot create nested user namespaces. Of /etc, only Debian's
    # alternatives symlinks are mounted, so cc, c++, awk and similar resolve.
    arguments = [ISOLATION_BINARY, '--unshare-user', '--disable-userns',
                 '--unshare-all', '--die-with-parent',
                 '--new-session', '--cap-drop', 'ALL', '--proc', '/proc',
                 '--dev', '/dev', '--tmpfs', '/tmp', '--dir', '/home/build',
                 '--dir', SANDBOX_CARGO_HOME,
                 '--bind', str(path), '/work', '--chdir', '/work']
    for directory in ('/usr', '/bin', '/sbin', '/lib', '/lib64', '/opt/rustup',
                      '/etc/alternatives'):
        if Path(directory).exists():
            arguments.extend(('--ro-bind', directory, directory))
    for directory in dependencies:
        arguments.extend(('--ro-bind', str(directory), f'{SANDBOX_CARGO_HOME}/{directory.name}'))
    for name, value in {
        'HOME': '/home/build', 'TMPDIR': '/tmp',
        'PATH': '/usr/local/bin:/usr/bin:/bin',
        'RUSTUP_HOME': '/opt/rustup', 'CARGO_HOME': SANDBOX_CARGO_HOME,
        'CARGO_NET_OFFLINE': 'true',
    }.items():
        arguments.extend(('--setenv', name, value))
    if status_fd is not None:
        arguments.extend(('--json-status-fd', str(status_fd)))
    return arguments + ['--', *command]


def launch_status(fd):
    """Read Bubblewrap's JSON status lines after it exited, without blocking.

    Bubblewrap writes child-pid after it creates the sandbox, before mount
    setup and exec. It writes exit-code only if the command was executed.
    A missing, oversized or malformed status does not confirm a launch.
    """
    data = bytearray()
    while len(data) <= MAX_LAUNCH_STATUS:
        try:
            chunk = os.read(fd, MAX_LAUNCH_STATUS + 1 - len(data))
        except BlockingIOError:
            break
        if not chunk:
            break
        data.extend(chunk)
    status = {}
    if len(data) > MAX_LAUNCH_STATUS:
        return status
    for line in data.split(b'\n')[:-1]:
        try:
            value = json.loads(line)
        except ValueError:
            return {}
        for key in ('child-pid', 'exit-code'):
            if isinstance(value, dict) and type(value.get(key)) is int:
                status.setdefault(key, value[key])
    return status


class JobError(ValueError):
    pass


def emit(job_id, state, **fields):
    return {'version': 1, 'job_id': job_id, 'state': state, **fields}


def validate(job_id, repo=None, revision=None, command=None):
    if not JOB_ID.fullmatch(job_id):
        raise JobError('expected job- followed by 32 lowercase hex digits')
    if repo is not None and repo != TRUSTED_REPOSITORY:
        raise JobError('build jobs require the trusted voltagecloud/ghost-kitchen repository')
    if revision is not None and not REVISION.fullmatch(revision):
        raise JobError('expected a full lowercase Git commit SHA')
    if command is not None and (
        not isinstance(command, list) or not command or not command[0] or len(command) > 64
        or len(json.dumps(command).encode()) > 4096
        or any(not isinstance(arg, str) or '\x00' in arg for arg in command)
    ):
        raise JobError('expected a bounded command argument list')


def execution_fingerprint(repo, revision, command):
    return hashlib.sha256(json.dumps(
        [repo, revision, command], separators=(',', ':'),
    ).encode()).hexdigest()


def key_for(job_id, file):
    return f"{os.environ['BUZZ_DEVELOPER_ID']}/workers/{job_id}/{file}.json"


def aws(operation, job_id, file, path, *options):
    try:
        return subprocess.run(
            ['aws', 's3api', operation, '--bucket', os.environ['BUZZ_CHECKPOINT_BUCKET'],
             '--key', key_for(job_id, file), *options, str(path)],
            capture_output=True, text=True, timeout=45,
        )
    except (OSError, subprocess.SubprocessError):
        raise JobError('job storage unavailable') from None


def record(job_id, file):
    with tempfile.TemporaryDirectory(prefix='buzz-job-') as directory:
        path = Path(directory) / 'record.json'
        response = aws('get-object', job_id, file, path, '--range', f'bytes=0-{MAX_RECORD}')
        if response.returncode:
            if '(NoSuchKey)' in response.stderr or '(404)' in response.stderr:
                return None
            raise JobError('job storage unavailable or unauthorized')
        data = path.read_bytes()
        if len(data) > MAX_RECORD:
            raise JobError('job record exceeds size limit')
        try:
            value = json.loads(data)
        except ValueError:
            raise JobError('job record is invalid') from None
        if not isinstance(value, dict) or value.get('version') != 1 or value.get('job_id') != job_id:
            raise JobError('job record does not match the requested identity')
        return value


def reserve(job_id, file, value):
    """Write once. Only an acknowledged new intent permits a claim creation."""
    with tempfile.TemporaryDirectory(prefix='buzz-job-') as directory:
        path = Path(directory) / 'record.json'
        path.write_text(json.dumps(value, separators=(',', ':')))
        response = aws('put-object', job_id, file, path, '--content-type', 'application/json',
                       '--if-none-match', '*', '--body')
        if response.returncode:
            if '(PreconditionFailed)' in response.stderr or '(412)' in response.stderr:
                return False
            raise JobError('job storage write unavailable or unauthorized')
        return True


def claim_for(job_id, repo, revision, command, minutes, pool, task_label, *, shutdown=None):
    if shutdown is None:
        shutdown = datetime.datetime.now(datetime.timezone.utc) + datetime.timedelta(minutes=minutes)
    env = {
        'BUZZ_WORKER_TASK': job_id, 'BUZZ_WORKER_JOB_REPO': repo,
        'BUZZ_WORKER_JOB_REVISION': revision,
        'BUZZ_WORKER_JOB_COMMAND': base64.b64encode(json.dumps(command).encode()).decode(),
        'BUZZ_WORKER_JOB_DEADLINE': str(int(shutdown.timestamp()) - 120),
    }
    return {
        'apiVersion': 'extensions.agents.x-k8s.io/v1beta1', 'kind': 'SandboxClaim',
        'metadata': {'name': f'worker-{job_id}', 'labels': {task_label: job_id}},
        'spec': {
            'warmPoolRef': {'name': pool},
            'env': [{'name': name, 'value': value} for name, value in env.items()],
            'lifecycle': {'shutdownTime': shutdown.strftime('%Y-%m-%dT%H:%M:%SZ'),
                          'shutdownPolicy': 'Delete', 'ttlSecondsAfterFinished': 3600},
        },
    }


def current_wake_scope():
    bound = os.environ.get('BUZZ_ACP_BOUND_SESSION')
    owner = os.environ.get('BUZZ_ACP_AGENT_OWNER')
    if not bound or not owner:
        return None
    return hashlib.sha256(json.dumps([owner, bound], separators=(',', ':')).encode()).hexdigest()


def wake_receipt(path):
    try:
        with os.fdopen(os.open(path, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW)) as receipt:
            metadata = os.fstat(receipt.fileno())
            if not stat.S_ISREG(metadata.st_mode) or metadata.st_size > 65:
                return None
            raw = receipt.read(66)
            if len(raw) > 65 or not re.fullmatch(r'[0-9a-f]{64}\n?', raw):
                return None
            return raw.strip()
    except (OSError, UnicodeError):
        return None


def regular_file(path):
    try:
        return stat.S_ISREG(os.lstat(path).st_mode)
    except OSError:
        return False


def describe_wake_delivery(job_id, result):
    inbox = os.environ.get('BUZZ_JOB_WAKE_INBOX')
    if not inbox or not current_wake_scope():
        return result
    intent = record(job_id, 'intent')
    if not intent or intent.get('wake_scope') != current_wake_scope():
        return result
    path = Path(inbox)
    reserved = wake_receipt(path / (job_id + '.enqueued'))
    if not reserved:
        if regular_file(path / (job_id + '.expired')):
            result['wake_delivery'] = 'expired'
            result['wake_next_step'] = ('The harness did not queue this wake before its deadline, '
                                        'and it will not send one. Read this outcome instead.')
        return result
    completed = wake_receipt(path / (job_id + '.acknowledged'))
    if reserved == completed:
        result['wake_delivery'] = 'acknowledged'
    else:
        result['wake_delivery'] = 'outcome_unknown'
        result['wake_next_step'] = 'Check the prior recipient turn before asking for another wake.'
    return result


def submitting_turn(wake_from):
    """Return the harness nonce of the active turn whose events include wake_from."""
    turns = Path(os.environ.get('BUZZ_JOB_WAKE_INBOX', '')) / 'turns'
    try:
        names = sorted(entry.name for entry in os.scandir(turns))[:2048]
    except OSError:
        return None
    for nonce in names:
        if not re.fullmatch(r'[0-9a-f]{32}', nonce) or (turns / (nonce + '.ended')).exists():
            continue
        try:
            with os.fdopen(os.open(turns / nonce, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW)) as turn:
                if not stat.S_ISREG(os.fstat(turn.fileno()).st_mode):
                    continue
                events = json.loads(turn.read(64 * 1024 + 1)).get('events')
        except (OSError, UnicodeError, ValueError, AttributeError):
            continue
        if isinstance(events, list) and wake_from in events:
            return nonce
    return None


def register_wake(job_id, shutdown):
    """Record a local receipt before requesting a worker in a bound session."""
    configured = os.environ.get('BUZZ_JOB_WAKE_INBOX')
    if not configured or not current_wake_scope():
        return
    directory = Path(configured)
    directory.mkdir(mode=0o700, parents=True, exist_ok=True)
    request = directory / (job_id + '.request')
    if request.is_file():
        return
    for previous in directory.glob('*.request'):
        job = previous.stem
        if JOB_ID.fullmatch(job) and (wake_receipt(directory / (job + '.enqueued'))
                                      or regular_file(directory / (job + '.expired'))):
            previous.unlink(missing_ok=True)
    if sum(1 for _ in directory.glob('*.request')) >= 64:
        raise JobError('this Sandbox has reached its build wake receipt limit')
    with tempfile.NamedTemporaryFile(mode='w', dir=directory) as temporary:
        temporary.write(str(int(shutdown)))
        temporary.flush()
        os.fsync(temporary.fileno())
        try:
            os.link(temporary.name, request)
        except FileExistsError:
            pass
    descriptor = os.open(directory, os.O_DIRECTORY)
    try:
        os.fsync(descriptor)
    finally:
        os.close(descriptor)


def submit(args, client):
    command = args.command
    if command[:1] == ['--']:
        command = command[1:]
    validate(args.id, args.repo, args.revision, command)
    wake_from = getattr(args, 'wake_from', None)
    if wake_from is not None and (not re.fullmatch(r'[0-9a-f]{64}', wake_from)
                                  or not current_wake_scope()):
        raise JobError('--wake-from requires a signed event ID in the bound owner thread')
    if not 3 <= args.minutes <= client.MAX_MINUTES:
        raise JobError(f'job lifetime must be 3-{client.MAX_MINUTES} minutes')
    fingerprint = hashlib.sha256(json.dumps(
        [args.repo, args.revision, command, args.minutes, wake_from], separators=(',', ':'),
    ).encode()).hexdigest()
    wake_turn = submitting_turn(wake_from) if wake_from is not None else None
    if wake_from is not None and wake_turn is None:
        # A retry may come from a later turn; it replays the recorded binding.
        prior = record(args.id, 'intent')
        if prior is None or prior.get('fingerprint') != fingerprint:
            raise JobError('--wake-from must name a request of the current turn')
    claim = claim_for(args.id, args.repo, args.revision, command, args.minutes,
                      client.POOL, client.TASK_LABEL)
    shutdown = datetime.datetime.fromisoformat(claim['spec']['lifecycle']['shutdownTime']).timestamp()
    intent = emit(args.id, 'reserved', revision=args.revision, fingerprint=fingerprint,
                  execution=execution_fingerprint(args.repo, args.revision, command),
                  shutdown=shutdown, dispatch_protocol=2, wake_scope=current_wake_scope(), wake_from=wake_from,
                  wake_turn=wake_turn)
    if not reserve(args.id, 'intent', intent):
        prior = record(args.id, 'intent')
        if prior is None or prior.get('fingerprint') != fingerprint:
            raise JobError('job ID already names a different submission')
        if prior.get('dispatch_protocol') != 2:
            return status(args.id, client)
        # Registration precedes the dispatch claim, so a claimed job already
        # registered. Registering again could wake twice after retirement.
        if record(args.id, 'dispatching') is not None:
            return status(args.id, client)
        intent = prior
        claim = claim_for(args.id, args.repo, args.revision, command, args.minutes,
                          client.POOL, client.TASK_LABEL,
                          shutdown=datetime.datetime.fromtimestamp(intent['shutdown'], datetime.timezone.utc))
    try:
        if wake_from is not None and intent.get('wake_scope') == current_wake_scope():
            register_wake(args.id, intent['shutdown'])
    except OSError:
        raise JobError('job wake registration unavailable; retry with the same job ID') from None
    # A reserved intent is safe to resume until a caller claims the POST.
    # Once dispatch is claimed, an absent acknowledgement requires status
    # reconciliation even if that claimant never reached the API server.
    if not reserve(args.id, 'dispatching', emit(args.id, 'dispatching')):
        return status(args.id, client)
    if time.time() >= intent['shutdown'] - 120:
        result = emit(args.id, 'unavailable', revision=args.revision,
                      summary='Worker dispatch window expired before submission.')
        reserve(args.id, 'outcome', result)
        return result
    if record(args.id, 'cancel') is not None:
        result = emit(args.id, 'canceled', revision=args.revision)
        reserve(args.id, 'outcome', result)
        return result
    try:
        client.api('POST', client.claims_path(), claim)
    except client.Refused as error:
        if error.status in (400, 401, 403, 404, 422, 429):
            result = emit(args.id, 'unavailable', revision=args.revision,
                          summary=f'Worker claim refused (HTTP {error.status}).')
            reserve(args.id, 'outcome', result)
            return result
        return ambiguous(args.id, args.revision)
    except OSError:
        return ambiguous(args.id, args.revision)
    reserve(args.id, 'submitted', emit(args.id, 'submitted'))
    if record(args.id, 'cancel') is not None:
        return status(args.id, client, cancel=True)
    return emit(args.id, 'submitted', revision=args.revision)


def ambiguous(job_id, revision):
    # The claim request may have committed. Never replay its side effect.
    return emit(job_id, 'unknown', revision=revision,
                next_step='Check job status with this ID before starting another job.')


def active_claim(job_id, client):
    try:
        claim = client.api('GET', client.claims_path(f'worker-{job_id}'))
    except client.Refused as error:
        if error.status == 404:
            return None
        raise JobError('worker claim unavailable or unauthorized') from None
    if claim['metadata'].get('labels', {}).get(client.TASK_LABEL) != job_id:
        raise JobError('worker claim does not match the job identity')
    return claim


def status(job_id, client, cancel=False, for_wake=False):
    validate(job_id)
    intent = record(job_id, 'intent')
    if intent is None:
        raise JobError('job ID was not submitted or its record is unavailable')
    if for_wake and (not current_wake_scope() or intent.get('wake_scope') != current_wake_scope()
                     or not re.fullmatch(r'[0-9a-f]{64}', intent.get('wake_from') or '')
                     or not re.fullmatch(r'[0-9a-f]{32}', intent.get('wake_turn') or '')):
        raise JobError('job is outside the current owner and thread binding')
    revision = intent.get('revision')
    if not isinstance(revision, str) or not REVISION.fullmatch(revision):
        raise JobError('job intent has an invalid revision')
    outcome = record(job_id, 'outcome')
    if outcome is not None:
        if outcome.get('revision') != revision or outcome.get('tested_revision') not in (None, revision):
            raise JobError('worker reported a different revision')
        return outcome
    if cancel:
        reserve(job_id, 'cancel', emit(job_id, 'cancel_requested'))
    canceled = record(job_id, 'cancel') is not None
    claim = active_claim(job_id, client)
    if canceled:
        if claim is not None:
            try:
                client.api('DELETE', client.claims_path(f'worker-{job_id}'), {
                    'preconditions': {'uid': claim['metadata']['uid']},
                })
            except client.Refused as error:
                if error.status != 404:
                    raise JobError('cancellation recorded but worker deletion is unavailable') from None
            return emit(job_id, 'cancel_requested', revision=revision)
        submitted = record(job_id, 'submitted') is not None
        deadline_known = isinstance(intent.get('shutdown'), (float, int))
        expired = deadline_known and time.time() >= intent['shutdown']
        state = 'canceled' if not cancel and (submitted or expired) else 'cancel_requested'
        return emit(job_id, state, revision=revision)
    if claim is None:
        state = 'lost' if record(job_id, 'submitted') is not None else 'unknown'
        return emit(job_id, state, revision=revision,
                    next_step='No worker outcome was recorded. Check before submitting a new job.')
    if for_wake and time.time() >= intent['shutdown'] + 120:
        return emit(job_id, 'unavailable', revision=revision,
                    summary='No terminal worker outcome was established before the wake deadline.')
    return emit(job_id, 'pending', revision=revision)


def wake_status(job_id, client):
    result = status(job_id, client, for_wake=True)
    intent = record(job_id, 'intent')
    if not intent or intent.get('wake_scope') != current_wake_scope():
        raise JobError('job wake authorization is unavailable')
    result['wake_from'] = intent['wake_from']
    result['wake_turn'] = intent['wake_turn']
    result['wake_until'] = int(intent['shutdown']) + 120
    return result


def configure_parser(actions):
    parser = actions.add_parser('job', help='Submit, inspect, or cancel a build/test worker job')
    jobs = parser.add_subparsers(dest='job_action', required=True)
    request = jobs.add_parser('submit', help='Start a job pinned to a Git commit')
    request.add_argument('--id', required=True, help='Stable job-<32 lowercase hex digits>')
    request.add_argument('--repo', required=True)
    request.add_argument('--revision', required=True)
    request.add_argument('--wake-from', help='Signed request event in the current bound thread')
    request.add_argument('--minutes', type=int, default=60)
    request.add_argument('command', nargs='...')
    for action in ('status', 'cancel'):
        job = jobs.add_parser(action)
        job.add_argument('id')
        if action == 'status':
            job.add_argument('--for-wake', action='store_true', help=argparse.SUPPRESS)


class Job:
    def __init__(self, env, workspace):
        self.id = env['BUZZ_WORKER_TASK']
        self.repo = env['BUZZ_WORKER_JOB_REPO']
        self.revision = env['BUZZ_WORKER_JOB_REVISION']
        self.command = json.loads(base64.b64decode(env['BUZZ_WORKER_JOB_COMMAND'], validate=True))
        validate(self.id, self.repo, self.revision, self.command)
        self.deadline = int(env['BUZZ_WORKER_JOB_DEADLINE'])
        if self.deadline - time.time() > 7200:
            raise JobError('job deadline is invalid')
        self.path = workspace / self.id / 'repo'
        self.started = time.monotonic()

    def remaining(self):
        remaining = self.deadline - time.time()
        if remaining <= 0:
            raise subprocess.TimeoutExpired('job', self.deadline)
        return remaining

    def require_admission(self):
        intent = record(self.id, 'intent')
        if not intent or intent.get('execution') != execution_fingerprint(
            self.repo, self.revision, self.command,
        ) or int(intent['shutdown']) - 120 != self.deadline:
            raise JobError('job does not match durable admission')

    def checkout(self, git, env=None):
        self.path.parent.mkdir(parents=True, exist_ok=True)
        if not (self.path / '.git').is_dir():
            git('init', str(self.path), timeout=self.remaining())
        git('fetch', '--no-tags', '--depth=1', self.repo, self.revision,
            cwd=self.path, env=env, timeout=self.remaining())
        git('checkout', '--detach', 'FETCH_HEAD', cwd=self.path, timeout=self.remaining())
        self.verify(git)

    def verify(self, git):
        result = git('rev-parse', 'HEAD', cwd=self.path, timeout=self.remaining())
        if result.stdout.strip() != self.revision:
            raise JobError('checkout did not match the requested revision')

    def prefetch(self, run_runtime):
        """Fetch the checkout's locked Cargo dependencies for an offline build.

        The build sandbox has no network. The controller fetches with its own
        network but without credentials: only PATH and RUSTUP_HOME pass
        through, into a per-job Cargo home. Cargo runs from that home, not
        the checkout, so the checkout's Cargo configuration is not read here.
        Returns the directories to mount read-only in the sandbox and an
        outcome if the fetch did not succeed.
        """
        manifest = self.path / 'Cargo.toml'
        if not manifest.is_file() or not (self.path / 'Cargo.lock').is_file():
            return (), None
        home = self.path.parent / 'cargo'
        home.mkdir(exist_ok=True)
        env = {'HOME': str(home), 'CARGO_HOME': str(home), 'CARGO_TERM_COLOR': 'never'}
        env.update({name: os.environ[name] for name in ('PATH', 'RUSTUP_HOME') if name in os.environ})
        code, _, reason, log = run_runtime(
            ['cargo', 'fetch', '--locked', '--manifest-path', str(manifest)], home,
            self.remaining(), env=env, log_path=self.path.parent / 'job.log',
        )
        if reason == 'timeout':
            return (), self.outcome('timed_out', 'The worker time limit expired while fetching dependencies.',
                                    log=log)
        if reason != 'exit' or code != 0:
            return (), self.outcome('unavailable', 'The worker could not fetch the locked Cargo dependencies.',
                                    log=log)
        # The command's own log replaces the fetch log.
        (self.path.parent / 'job.log').unlink(missing_ok=True)
        return tuple(home / name for name in ('registry', 'git') if (home / name).is_dir()), None

    def outcome(self, state, summary, tested=None, code=None, log=None):
        # log: 'retained', 'truncated' (final output only) or 'none'.
        log = log or 'none'
        result = emit(self.id, state, revision=self.revision, tested_revision=tested, exit_code=code,
                      summary=summary, log=log,
                      elapsed_ms=round((time.monotonic() - self.started) * 1000))
        if state != 'passed':
            result['next_step'] = (
                f'Inspect work/{self.id}/job.log on the worker while the worker is available.'
                + (' It keeps only the final output.' if log == 'truncated' else '')
                if log != 'none' else 'No worker log was retained for this job.'
            )
        if reserve(self.id, 'outcome', result):
            return result
        saved = record(self.id, 'outcome')
        if saved is None:
            raise JobError('job outcome was already written but is unavailable')
        return saved

    def run(self, env, git, run_runtime):
        self.require_admission()
        existing = record(self.id, 'outcome')
        if existing is not None:
            return existing
        if record(self.id, 'cancel') is not None:
            return self.outcome('canceled', 'The job was canceled before running.')
        if not reserve(self.id, 'started', emit(self.id, 'started')):
            return ambiguous(self.id, self.revision)
        events = heavy.JobEvents(env)
        result = self._execute(env, git, run_runtime, events)
        state = result.get('state')
        outcome = 'skipped' if state == 'canceled' else 'errored'
        if state in ('passed', 'failed'):
            outcome = state
        events.finish('worker', outcome)
        return result

    def _execute(self, env, git, run_runtime, events):
        try:
            self.verify(git)
            dependencies, failed = self.prefetch(run_runtime)
            if failed is not None:
                return failed
            process_env = {name: env[name] for name in COMMAND_ENV if name in env}
            address = env.get('BUZZ_HEAVY_GATE', heavy.DEFAULT_GATE)
            if address in ('', 'off'):
                events.bypass = 'off'
                slot = contextlib.nullcontext()
            else:
                slot = events.acquire(address, deadline=time.monotonic() + self.remaining())
                if slot is None:
                    raise JobError('build worker could not reserve a gate slot')
            with slot:
                if record(self.id, 'cancel') is not None:
                    return self.outcome('canceled', 'The job was canceled before execution.')
                # Cargo also needs the checkout's pinned toolchain offline.
                check = subprocess.run(
                    isolated_command(self.path, ['/bin/sh', '-c', 'command -v -- "$1" >/dev/null && '
                                                '{ [ "$1" != cargo ] || cargo -V >/dev/null; }',
                                                'build-preflight', self.command[0]], dependencies=dependencies),
                    cwd=self.path, env=process_env, stdin=subprocess.DEVNULL,
                    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                    timeout=min(5, self.remaining()), check=False,
                )
                if check.returncode:
                    raise JobError('build isolation boundary or executable is unavailable')
                if record(self.id, 'cancel') is not None:
                    return self.outcome('canceled', 'The job was canceled before execution.')
                status, writer = os.pipe()
                try:
                    os.set_blocking(status, False)
                    with events.executing():
                        code, _, reason, log = run_runtime(
                            isolated_command(self.path, self.command, writer, dependencies), self.path,
                            self.remaining(), env=process_env,
                            log_path=self.path.parent / 'job.log', pass_fds=(writer,),
                        )
                    os.close(writer)
                    writer = None
                    launch = launch_status(status)
                finally:
                    os.close(status)
                    if writer is not None:
                        os.close(writer)
        except (TimeoutError, subprocess.TimeoutExpired):
            return self.outcome('timed_out', 'The worker time limit expired before execution.')
        except (JobError, OSError, subprocess.SubprocessError, RuntimeError):
            return self.outcome('unavailable', 'The worker could not verify or contain execution.')
        # A normal exit counts as a launch only if Bubblewrap reports the
        # command's exit-code. A timeout or signal can stop it after child-pid.
        if 'exit-code' not in launch and (reason == 'exit' or 'child-pid' not in launch):
            if reason == 'timeout':
                return self.outcome('timed_out', 'The worker time limit expired before the command started.',
                                    log=log)
            if reason == 'signal':
                return self.outcome('interrupted', 'The worker received a signal before the command started.',
                                    log=log)
            return self.outcome('unavailable', 'The build sandbox did not start the command.', log=log)
        tested = self.revision
        if reason == 'timeout':
            return self.outcome('timed_out', 'The worker time limit expired.', tested, code, log)
        if reason == 'signal':
            return self.outcome('interrupted', 'The worker or its command received a signal.', tested, code, log)
        code = launch['exit-code']
        if code == 0:
            return self.outcome('passed', 'The build or test passed.', tested, code, log)
        return self.outcome('failed', 'The build or test exited unsuccessfully.', tested, code, log)

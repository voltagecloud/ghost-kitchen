#!/usr/bin/python3 -I
"""Publish staged changes from an isolated Order Up job. No shared credentials or Git config."""
import argparse
import contextlib
import datetime
import hashlib
import http.client
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import resource
import select
import shutil
import socket
import ssl
import stat
import struct
import subprocess
import sys
import tempfile
import threading
import time
import types
import urllib.error
import urllib.parse
import urllib.request

SERVER = "/run/buzz-observations/job-git.sock"
CLIENT = "/run/buzz-tools-observations/job-git.sock"
MAX_PATCH = 16 * 1024 * 1024
MAX_BODY = 60000
MAX_HEADER = 80 * 1024
MAX_WORKER_PROPOSAL_JSON = 64 * 1024
MAX_PACK = 1024 * 1024 * 1024
BRANCH = r'order-up/[a-zA-Z0-9][a-zA-Z0-9_-]{0,150}'
REPO = r'[A-Za-z0-9._-]+/[A-Za-z0-9._-]+'
OID = r'[a-f0-9]{40}'
RUN_ID = r'[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}'
SHA256 = r'[0-9a-f]{64}'
PUBKEY = r'[0-9a-f]{64}'
WORKFLOW_PATH = r'\.github/workflows/[A-Za-z0-9][A-Za-z0-9._-]{0,127}\.ya?ml'
TEMPLATE_PATH = r'[A-Za-z0-9._/-]{1,256}'
MAX_WORKFLOW_BYTES = 1024 * 1024
WORKFLOW_MERGE_MODE = 'human_manual'
SOURCE_ID = r'[a-z0-9][a-z0-9-]{0,62}'
BASE_REF = r'[A-Za-z0-9][A-Za-z0-9._/-]{0,99}'
MAX_SOURCES = 32
MAX_SOURCE_PACK = 256 * 1024 * 1024
MAX_CHECKOUT_BYTES = 512 * 1024 * 1024
MAX_CHECKOUT_ENTRIES = 100000
MAX_TREE_LISTING = 32 * 1024 * 1024
MAX_SOURCE_DIFF = 256 * 1024 * 1024
MAX_SOURCE_COMMITS = 1000
SOURCE_DEPTHS = (64, 512, 4096)
MAX_BOUNDARY = 20000
MAX_BOUNDARY_BYTES = 1024 * 1024
SOURCE_TIMEOUT = 240
# Opt-in Terraform tooling delivery. Fixed inputs only: the provider never
# accepts a location, checksum or name from the tools side.
TOOLING_ID = 'terraform-helm'
TOOLING_COMMIT = 'c2c5e66165991548691c0ad142ffcbfd5d6e4123'
TOOLING_SCHEME = 'https'
TOOLING_FILES = (
    ('terraform-helm.sh',
     'https://raw.githubusercontent.com/voltagecloud/ghost-kitchen/' + TOOLING_COMMIT
     + '/voltage/images/buzz-agent/terraform-helm.sh',
     '268d53e61328c60fe6ec0da6e2750142479c17d27189160375507e5ada0e4193', 64 * 1024),
    ('helm-v3.17.3-linux-arm64.tar.gz',
     'https://get.helm.sh/helm-v3.17.3-linux-arm64.tar.gz',
     '7944e3defd386c76fd92d9e6fec5c2d65a323f6fadc19bfb5e704e3eee10348e', 32 * 1024 * 1024),
)
TOOLING_FETCH_SECONDS = 120
TOOLING_READ_SECONDS = 15


class Refused(Exception):
    """Only fixed, non-sensitive messages cross the process boundary."""

    def __init__(self, reason='request refused', *, code='policy_denied', retryable=False, extra=None):
        super().__init__(reason)
        self.code = code
        self.retryable = bool(retryable)
        self.extra = dict(extra) if extra else {}


def _shutdown(sock):
    try:
        sock.shutdown(socket.SHUT_RDWR)
    except OSError:
        pass


def check(condition, reason='request refused', *, code='policy_denied', retryable=False, extra=None):
    if not condition:
        raise Refused(reason, code=code, retryable=retryable, extra=extra)


def _utc_now_iso():
    return datetime.datetime.now(datetime.timezone.utc).strftime('%Y-%m-%dT%H:%M:%SZ')


def _format_expiry(ts):
    return datetime.datetime.fromtimestamp(ts, tz=datetime.timezone.utc).strftime('%Y-%m-%dT%H:%M:%SZ')


def execute(args, env, cwd, data=b'', output=subprocess.PIPE, timeout=180, limit=None):
    def bound():
        resource.setrlimit(resource.RLIMIT_FSIZE, (limit, limit))
    try:
        result = subprocess.run(args, env=env, cwd=cwd, input=data, stdout=output,
                                stderr=subprocess.DEVNULL, timeout=timeout,
                                preexec_fn=bound if limit else None)
    except subprocess.TimeoutExpired:
        raise Refused('Git operation timed out', code='timeout', retryable=True) from None
    check(result.returncode == 0, 'Git operation failed', code='git_failed', retryable=True)
    return result.stdout


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args):
        return None


class DeadlineRaw(io.RawIOBase):
    """Receive side of a tooling socket. Every receive, including each one made while
    http.client parses the status line, headers and chunk framing, is first checked
    against the absolute deadlines and then limited to what remains of them."""
    def __init__(self, sock, limit, per_read, release):
        super().__init__()
        self.sock, self.limit, self.per_read, self.release = sock, limit, per_read, release

    def readable(self):
        return True

    def close(self):
        if not self.closed:
            super().close()
            self.release()

    def readinto(self, buf):
        self.sock.settimeout(max(min(self.per_read(), self.limit()), 0.001))
        return self.sock.recv_into(buf)


class DeadlineSocket:
    """Socket handed to http.client so that no send or receive escapes the deadlines."""
    def __init__(self, sock, limit, per_read):
        self.sock, self.limit, self.per_read, self.users = sock, limit, per_read, 1

    def makefile(self, mode='rb', *args, **kwargs):
        # Like socket.makefile, the reader keeps the socket open until it is closed too, because
        # http.client closes the connection while the response body is still unread.
        if mode != 'rb':
            raise OSError('unsupported mode')
        self.users += 1
        return io.BufferedReader(DeadlineRaw(self.sock, self.limit, self.per_read, self.close))

    def sendall(self, data, *args):
        self.sock.settimeout(max(min(self.per_read(), self.limit()), 0.001))
        return self.sock.sendall(data, *args)

    def settimeout(self, seconds):
        pass  # the deadline objects own every timeout

    def close(self):
        self.users -= 1
        if self.users <= 0:
            self.sock.close()

    def __getattr__(self, name):
        return getattr(self.sock, name)


class Forge:
    """All provider work stays in a fresh private directory. Never enter a tools checkout."""
    def __init__(self, root, settings):
        self.root = root
        self.expires = settings['expires']
        self.repo = settings['repository']
        self.base = settings['base']
        self.branch = settings['branch']
        self.default_token = settings['token']
        self.tokens = settings.get('tokens', {})
        self.policy_base = None
        self.protected = set()
        self.repair = None
        if 'publish_policy' in settings:
            policy = settings['publish_policy']
            check(isinstance(policy, dict) and 'workflow_draft' not in policy
                  and 'parent_pr' not in policy
                  and isinstance(policy.get('base'), str)
                  and re.fullmatch(OID, policy['base']), 'invalid publish base')
            rules = policy.get('protected_paths')
            check(isinstance(rules, list) and 0 < len(rules) <= 128
                  and all(isinstance(rule, str) and 0 < len(rule) <= 256
                          and not rule.startswith('/') and '\0' not in rule and rule.strip('/')
                          for rule in rules), 'invalid protected path list')
            self.repair = policy.get('repair')
            if self.repair is not None:
                check(isinstance(self.repair, dict)
                      and type(self.repair.get('number')) is int and 0 < self.repair['number'] < 10**10
                      and isinstance(self.repair.get('branch'), str) and re.fullmatch(BRANCH, self.repair['branch'])
                      and isinstance(self.repair.get('head'), str) and re.fullmatch(OID, self.repair['head']),
                      'invalid draft repair settings')
            self.policy_base = policy['base']
            self.protected = {rule.rstrip('/').encode() for rule in rules}
        self.sources = parse_sources(settings.get('sources'))
        self.pinned_prs = {}
        # Only the launch policy can enable this. Absent means denied.
        tooling = settings.get('tooling')
        check(tooling is None or tooling == [TOOLING_ID], 'invalid tooling setting')
        self.tooling = tooling is not None
        allow_open = settings.get('allow_open_revision', False)
        check(type(allow_open) is bool, 'invalid allow_open_revision setting')
        self.allow_open_revision = allow_open
        self.revision = settings.get('revision')
        self.revision_head = None
        if 'revision' in settings:
            pin = self.revision
            check(allow_open and self.repair is None and self.policy_base is not None
                  and isinstance(pin, dict) and set(pin) == {'number', 'branch', 'head'}
                  and type(pin['number']) is int and 0 < pin['number'] < 10**10
                  and isinstance(pin['branch'], str) and re.fullmatch(BRANCH, pin['branch'])
                  and isinstance(pin['head'], str) and re.fullmatch(OID, pin['head']),
                  'invalid PR revision scope')
            self.revision = types.MappingProxyType(dict(pin))
            self.revision_head = pin['head']
            self.branch = pin['branch']
        self.workflow_draft = parse_workflow_draft(
            settings.get('workflow_draft'),
            repo=self.repo,
            base_ref=self.base,
            branch=self.branch,
            expires=self.expires,
            policy_base=self.policy_base,
        )
        self._workflow_draft_used = False
        if self.workflow_draft is not None:
            check(self.revision is None and self.repair is None and not self.allow_open_revision,
                  'workflow draft is limited to a single new draft PR')
        self.parent_pr = parse_parent_pr(settings.get('parent_pr'))
        self._resolved_parent = None
        if self.parent_pr is not None:
            check(self.policy_base is not None and bool(self.protected),
                  'stacked parent PR requires a valid publish policy')
            check(not self.allow_open_revision, 'stacked parent PR is draft-only')
            check(self.revision is None, 'stacked parent PR cannot combine with PR revision')
            check(self.workflow_draft is None, 'stacked parent PR cannot combine with workflow draft')
            if self.repair is not None:
                check(self.repair['number'] != self.parent_pr['number']
                      and self.repair['branch'] == self.branch,
                      'invalid draft repair settings')
        read_only = settings.get('read_only', False)
        check(type(read_only) is bool, 'invalid read_only setting')
        self.read_only = read_only
        self.review_pr = parse_review_pr(settings.get('review_pr'))
        if self.review_pr is not None:
            check(self.read_only, 'review PR pin requires read-only mode')
        if self.read_only:
            check(not self.allow_open_revision and self.revision is None
                  and self.workflow_draft is None and self.parent_pr is None
                  and self.repair is None,
                  'read-only mode cannot combine with write leases')
        self.run_id = settings.get('run')
        self.attempt = settings.get('attempt')
        workflow_proposal_only = settings.get('workflow_proposal_only', False)
        check(type(workflow_proposal_only) is bool, 'invalid workflow_proposal_only setting')
        self.workflow_proposal_only = False
        self.workflow_proposal = None
        self.proposal_dir = None
        self.review_only_proposal_dir = None
        self.handoff_stager = None
        self.review_only_stager = None
        if workflow_proposal_only or settings.get('workflow_proposal') is not None:
            check(workflow_proposal_only and isinstance(settings.get('workflow_proposal'), dict),
                  'workflow proposal requires proposal-only mode')
            check(self.revision is None and self.repair is None and self.parent_pr is None
                  and self.workflow_draft is None and not self.read_only
                  and self.review_pr is None and not self.allow_open_revision
                  and self.policy_base is None and not self.protected
                  and not self.sources and not self.tooling
                  and 'identity' not in settings,
                  'workflow proposal-only mode cannot combine with write, review, or privileged settings')
            wp_mod = _load_workflow_publisher()
            raw_prop = settings['workflow_proposal']
            check(raw_prop.get('proposal_only') is True, 'workflow proposal requires proposal-only mode')
            prop_base = raw_prop.get('base')
            check(isinstance(prop_base, str) and re.fullmatch(OID, prop_base),
                  'invalid workflow proposal base')
            expires_at = raw_prop.get('expires_at')
            check(type(expires_at) is int and time.time() < expires_at <= self.expires,
                  'workflow proposal scope expired or exceeds grant', code='grant_expired')
            check(isinstance(self.run_id, str) and re.fullmatch(RUN_ID, self.run_id)
                  and self.branch == f'order-up/pa-{self.run_id[:8]}-{self.run_id[:8]}',
                  'invalid workflow proposal run or branch')
            opt_in_subset = {
                k: raw_prop[k]
                for k in ('enabled', 'approved_workflows', 'approved_ci_tests', 'proposal_dir', 'handoff')
                if k in raw_prop
            }
            try:
                prop_paths = wp_mod.validate_v2_paths(raw_prop.get('paths'))
                parsed_prop = wp_mod.parse_operator_opt_in(opt_in_subset)
            except wp_mod.PublisherRefusal as err:
                raise Refused(str(err), code=err.category.value) from None
            check(parsed_prop['approved_workflows'] | parsed_prop['approved_ci_tests'] == set(prop_paths),
                  'workflow proposal paths mismatch')
            if parsed_prop['handoff']['enabled']:
                check(wp_mod.is_valid_decimal_attempt(self.attempt),
                      'workflow proposal handoff requires a canonical decimal attempt',
                      code='attempt_mismatch')
                try:
                    assignment = wp_mod.TrustedProposalAssignment(
                        run=self.run_id,
                        attempt=self.attempt,
                        repository=self.repo,
                        base_ref=self.base,
                        base=prop_base,
                        branch=self.branch,
                        approved_paths=tuple(prop_paths),
                    )
                    self.handoff_stager = wp_mod.ProposalHandoffStager(
                        Path(parsed_prop['handoff']['staging_dir']),
                        assignment=assignment,
                        enabled=True,
                    )
                    self.review_only_stager = wp_mod.ReviewOnlyHandoffStager(
                        Path(parsed_prop['handoff']['staging_dir']),
                        assignment=assignment,
                        enabled=True,
                    )
                except wp_mod.PublisherRefusal as err:
                    raise Refused(str(err), code=err.category.value) from None
            self.workflow_proposal_only = True
            self.workflow_proposal = {
                'enabled': True,
                'proposal_only': True,
                'base': prop_base,
                'paths': tuple(prop_paths),
                'approved_workflows': parsed_prop['approved_workflows'],
                'approved_ci_tests': parsed_prop['approved_ci_tests'],
                'expires_at': expires_at,
                'handoff_enabled': parsed_prop['handoff']['enabled'],
            }
            self.policy_base = prop_base
            self.expires = min(self.expires, expires_at)
            self.proposal_dir = Path(
                raw_prop.get('proposal_dir', '/run/buzz-job/private/workflow-proposals')
            )
            self.review_only_proposal_dir = self.proposal_dir / wp_mod.REVIEW_ONLY_SUBDIR
        mirror_dir = settings.get('mirror_dir')
        if mirror_dir is not None:
            check(isinstance(mirror_dir, str) and bool(mirror_dir) and '\0' not in mirror_dir,
                  'invalid mirror_dir setting')
            mirror_path = Path(mirror_dir)
            check(mirror_path.is_absolute() and '..' not in mirror_path.parts,
                  'invalid mirror_dir setting')
            self.mirror_dir = mirror_path
        else:
            self.mirror_dir = None
        self.url = 'https://github.com/' + self.repo + '.git'
        self.env = dict(PATH='/usr/bin:/bin', HOME=str(root), LANG='C.UTF-8',
                        GIT_CONFIG_NOSYSTEM='1', GIT_CONFIG_GLOBAL='/dev/null',
                        GIT_TERMINAL_PROMPT='0')
        self.git('init', '--bare', '--quiet')
        base_git_config = [
            ('core.hooksPath', '/dev/null'),
            ('http.followRedirects', 'false'),
            ('protocol.allow', 'never'),
            ('protocol.https.allow', 'always'),
        ]
        if not self.read_only and not self.workflow_proposal_only:
            identity = settings['identity']
            key = root / 'key'
            key.write_text(identity['ssh_signing_key'].rstrip() + '\n')
            key.chmod(0o600)
            base_git_config.extend([
                ('user.name', identity['name']),
                ('user.email', identity['email']),
                ('user.signingKey', str(key)),
                ('gpg.format', 'ssh'),
            ])
        for name, value in base_git_config:
            self.git('config', '--local', name, value)

    def live(self):
        check(time.time() < self.expires, 'job grant expired', code='grant_expired')

    def credential(self, repo):
        token = self.tokens.get(repo.split('/')[0].lower(), self.default_token)
        check(token, 'missing GitHub credential', code='github_denied')
        return token

    def git(self, *args, data=b'', output=subprocess.PIPE, remote=False, timeout=180, cwd=None, limit=None):
        self.live()
        env = self.env
        if remote:
            env = dict(env, GH_TOKEN=self.credential(self.repo if remote is True else remote), GH_PROMPT_DISABLED='1')
            args = ('-c', 'credential.useHttpPath=true', '-c', 'credential.helper=!/usr/bin/gh auth git-credential', *args)
        return execute(['git', *args], env, cwd or self.root, data, output, timeout=timeout, limit=limit)

    def api(self, path, body=None):
        self.live()
        url = 'https://api.github.com/' + path
        repo = path.split('/')[1] if path.startswith('repos/') else self.repo
        headers = {'Authorization': 'Bearer ' + self.credential(repo), 'Accept': 'application/vnd.github+json',
                   'Content-Type': 'application/json', 'User-Agent': 'buzz-job-git'}
        req = urllib.request.Request(url, json.dumps(body).encode() if body else None, headers)
        try:
            with urllib.request.build_opener(NoRedirect).open(req, timeout=30) as reply:
                return json.loads(reply.read(2 * 1024 * 1024))
        except urllib.error.HTTPError as e:
            if e.code == 404:
                raise Refused('GitHub rejected the request (HTTP 404)',
                              code='repository_inaccessible', retryable=False) from None
            if e.code == 429 or e.code >= 500:
                raise Refused('GitHub rejected the request (HTTP %d)' % e.code,
                              code='github_unavailable', retryable=True) from None
            raise Refused('GitHub rejected the request (HTTP %d)' % e.code,
                          code='github_denied', retryable=False) from None
        except TimeoutError:
            raise Refused('GitHub API request timed out', code='timeout', retryable=True) from None
        except urllib.error.URLError:
            raise Refused('GitHub API connection failed', code='connection_failed', retryable=True) from None

    def resolve_parent_pr(self):
        """Resolve and verify the pinned parent PR live from GitHub."""
        self.live()
        number = self.parent_pr['number']
        expected_sha = self.parent_pr['expected_sha']
        pr = self.api(f'repos/{self.repo}/pulls/{number}')
        check(isinstance(pr, dict) and pr.get('number') == number, 'invalid parent pull request metadata')
        check(pr.get('state') == 'open'
              and type(pr.get('merged', False)) is bool and not pr.get('merged', False),
              'parent pull request must be open and unmerged')
        base, head = pr.get('base') or {}, pr.get('head') or {}
        base_repo, head_repo = base.get('repo') or {}, head.get('repo') or {}
        check(base_repo.get('full_name') == self.repo
              and head_repo.get('full_name') == self.repo
              and (('id' not in base_repo and 'id' not in head_repo)
                   or base_repo.get('id') == head_repo.get('id'))
              and not (head_repo.get('fork') is True and base_repo.get('fork') is not True),
              'parent pull request must be a same-repository nonfork PR')
        check(base.get('ref') == self.base, 'parent pull request base does not match enrolled default')
        parent_branch = head.get('ref')
        check(isinstance(parent_branch, str) and re.fullmatch(BASE_REF, parent_branch, re.ASCII)
              and '..' not in parent_branch and '//' not in parent_branch
              and not parent_branch.endswith(('/', '.lock'))
              and parent_branch != self.base and parent_branch != self.branch,
              'invalid parent pull request branch')
        check(head.get('sha') == expected_sha, 'parent pull request head does not match pinned commit')
        if self._resolved_parent is not None:
            check(parent_branch == self._resolved_parent['branch'], 'parent pull request branch changed')
        resolved = {'number': number, 'branch': parent_branch, 'head': expected_sha, 'base': self.base}
        self._resolved_parent = resolved
        return resolved

    def _verify_parent_ancestry(self, parent, *, child_branch=None, child_head=None):
        """Verify parent branch head, full ancestry to trusted default, and child ancestry."""
        with tempfile.TemporaryDirectory(dir=self.root) as scratch:
            work = Path(scratch)

            def g(*args, **kw):
                return self.git(*args, cwd=work, limit=MAX_SOURCE_PACK, **kw)

            def fetch(*refs, depth):
                g('fetch', '--quiet', f'--depth={depth}', '--no-tags', '--no-recurse-submodules',
                  self.url, *refs, remote=True, timeout=SOURCE_TIMEOUT)

            def covered(target_commit):
                text = (work / 'shallow').read_bytes() if (work / 'shallow').exists() else b''
                check(len(text) <= MAX_BOUNDARY_BYTES, 'ancestry not provable within bounds')
                edge = text.decode('ascii', 'strict').split()
                check(len(edge) <= MAX_BOUNDARY and all(re.fullmatch(OID, item) for item in edge),
                      'ancestry not provable within bounds')
                if not edge:
                    return True
                stdin = ''.join(item + '\n' for item in edge) + '^' + target_commit + '\n'
                return not g('rev-list', '--max-count=1', '--stdin', data=stdin.encode())

            g('init', '--bare', '--quiet')
            for name, value in [('core.hooksPath', '/dev/null'), ('http.followRedirects', 'false'),
                                ('protocol.allow', 'never'), ('protocol.https.allow', 'always'),
                                ('fetch.recurseSubmodules', 'false'), ('submodule.recurse', 'false')]:
                g('config', '--local', name, value)

            bases = []
            default_tip = None
            for depth in SOURCE_DEPTHS:
                fetch(f'+refs/heads/{self.base}:refs/verify/base',
                      f'+refs/heads/{parent["branch"]}:refs/verify/parent',
                      depth=depth)
                actual_parent = g('rev-parse', '--verify', 'refs/verify/parent^{commit}').decode().strip()
                check(actual_parent == parent['head'], 'parent pull request branch head moved')
                default_tip = g('rev-parse', '--verify', 'refs/verify/base^{commit}').decode().strip()
                try:
                    bases = g('merge-base', '--all', 'refs/verify/base', 'refs/verify/parent').decode().split()
                except Refused:
                    bases = []
                if bases and (len(bases) > 1 or covered(bases[0])):
                    break
                bases = []
            check(bases, 'parent pull request ancestry to default not provable within bounds')
            check(len(bases) == 1, 'ambiguous parent pull request merge base')
            merge_base = bases[0]
            compare = self.api(
                f"repos/{self.repo}/compare/{urllib.parse.quote(self.base, safe='/')}...{parent['head']}")
            check((compare.get('merge_base_commit') or {}).get('sha') == merge_base
                  and (compare.get('base_commit') or {}).get('sha') == default_tip,
                  'parent pull request ancestry could not be verified or default moved')

            if child_head is not None:
                check(child_branch == self.branch, 'child branch mismatch')
                descends = False
                for depth in SOURCE_DEPTHS:
                    fetch(f'+refs/heads/{child_branch}:refs/verify/child', depth=depth)
                    actual_child = g('rev-parse', '--verify', 'refs/verify/child^{commit}').decode().strip()
                    check(actual_child == child_head, 'child draft branch head moved')
                    try:
                        g('merge-base', '--is-ancestor', parent['head'], child_head)
                        descends = True
                        break
                    except Refused:
                        self.live()
                        continue
                check(descends, 'child draft branch does not descend from pinned parent commit')
            return default_tip

    def pull(self, number):
        check(type(number) is int and 0 < number < 10**10)
        stacked = self.parent_pr is not None
        if stacked:
            check(number != self.parent_pr['number'], 'cannot target parent pull request')
            check(self._resolved_parent is not None, 'parent pull request not resolved')
            target_base = self._resolved_parent['branch']
        else:
            target_base = self.base
        pr = self.api(f'repos/{self.repo}/pulls/{number}')
        draft = pr['draft']
        draft_ok = draft is True or (not stacked and self.allow_open_revision and draft is False)
        branch_ok = (re.fullmatch(BRANCH, pr['head']['ref'])
                     and ((draft is True and self.revision is None and not stacked)
                          or pr['head']['ref'] == self.branch))
        base_repo = (pr.get('base') or {}).get('repo')
        base_repo_ok = ((base_repo or {}).get('full_name') == self.repo) if (stacked or base_repo is not None) else True
        check(pr['state'] == 'open' and draft_ok and pr['number'] == number
              and type(pr.get('merged', False)) is bool and not pr.get('merged', False)
              and pr['base']['ref'] == target_base and base_repo_ok
              and (pr['head'].get('repo') or {}).get('full_name') == self.repo
              and branch_ok and pr['head']['ref'] != target_base
              and re.fullmatch(OID, pr['head']['sha'])
              and pr['user']['id'] == self.api('user')['id'],
              'expected your open Order Up PR in the assigned repository'
              if self.allow_open_revision
              else 'expected your open Order Up draft in the assigned repository')
        return pr['head']['ref'], pr['head']['sha']

    def _mirror_repo(self):
        if self.mirror_dir is None:
            return None
        if not (isinstance(self.repo, str) and '..' not in self.repo
                and re.fullmatch(REPO, self.repo, re.ASCII)):
            return None
        owner, repo = self.repo.split('/', 1)
        if owner in ('.', '..') or repo in ('.', '..'):
            return None
        owner_dir = self.mirror_dir / owner
        candidate = owner_dir / (repo + '.git')
        try:
            for directory in (self.mirror_dir, owner_dir, candidate):
                info = directory.lstat()
                if not stat.S_ISDIR(info.st_mode):
                    return None
            head_info = (candidate / 'HEAD').lstat()
            obj_info = (candidate / 'objects').lstat()
            if not (stat.S_ISREG(head_info.st_mode) and stat.S_ISDIR(obj_info.st_mode)):
                return None
            resolved_root = self.mirror_dir.resolve(strict=True)
            resolved_candidate = candidate.resolve(strict=True)
            if not resolved_candidate.is_relative_to(resolved_root) or resolved_candidate == resolved_root:
                return None
        except OSError:
            return None
        return candidate

    def _prefetch_mirror(self, branch):
        mirror = self._mirror_repo()
        if mirror is None:
            return False
        refs = [branch] if branch == self.base else [branch, self.base]
        for ref in refs:
            self.live()
            try:
                self.git('-c', 'protocol.file.allow=always',
                         '-c', 'safe.directory=' + str(mirror),
                         'fetch', '--quiet', '--depth=1', '--no-tags',
                         mirror.as_uri(), f'+refs/heads/{ref}:refs/mirror/{ref}',
                         timeout=30)
                return True
            except (Refused, subprocess.TimeoutExpired, OSError):
                continue
        return False

    def fetch(self, branch):
        self._prefetch_mirror(branch)
        self.git('fetch', '--quiet', '--depth=1', '--no-tags', self.url, 'refs/heads/' + branch, remote=True)
        return self.git('rev-parse', '--verify', 'FETCH_HEAD^{commit}').decode().strip()

    def fetch_pinned_base(self, base_oid):
        """Fetch an exact pinned base commit OID for proposal-only checkout."""
        self._prefetch_mirror(self.base)
        try:
            resolved = self.git('rev-parse', '--verify', base_oid + '^{commit}').decode().strip()
            if resolved == base_oid:
                return base_oid
        except Refused:
            self.live()
        self.git('fetch', '--quiet', '--depth=1', '--no-tags', '--no-recurse-submodules',
                 self.url, base_oid, remote=True)
        resolved = self.git('rev-parse', '--verify', 'FETCH_HEAD^{commit}').decode().strip()
        check(resolved == base_oid, 'pinned workflow proposal base commit did not match', code='base_drift')
        return resolved

    def source_url(self, repo):
        return 'https://github.com/' + repo + '.git'

    def _pack_pull(self, repo, number, head_sha, base_ref, pack, *, base_sha=None,
                   use_pr_ref=False, allow_base_sha_fallback=False, verify_current):
        url = self.source_url(repo)

        def fetch_and_resolve(work, base_spec, compare_base, expect_base_oid=None):
            def g(*args, **kw):
                return self.git(*args, cwd=work, limit=MAX_SOURCE_PACK, **kw)

            def fetch(*refs, depth):
                g('fetch', '--quiet', f'--depth={depth}', '--no-tags', '--no-recurse-submodules', url, *refs,
                  remote=repo, timeout=SOURCE_TIMEOUT)

            def fetch_head(depth):
                if use_pr_ref:
                    try:
                        fetch(f'+refs/pull/{number}/head:refs/snapshot/head', depth=depth)
                    except Refused as err:
                        self.live()
                        if str(err) != 'Git operation failed':
                            raise
                        try:
                            fetch('+' + head_sha + ':refs/snapshot/head', depth=depth)
                        except Refused as err2:
                            self.live()
                            if str(err2) != 'Git operation failed':
                                raise
                            raise Refused('pull request objects unavailable') from None
                    actual = g('rev-parse', '--verify', 'refs/snapshot/head^{commit}').decode().strip()
                    check(actual == head_sha, 'pull request head did not match')
                else:
                    fetch('+' + head_sha + ':refs/snapshot/head', depth=depth)
                    check(g('rev-parse', 'refs/snapshot/head').decode().strip() == head_sha,
                          'pull request head did not match')

            def covered(merge_base):
                # Every commit hidden by the shallow boundary must be an ancestor of the base,
                # so no unseen common ancestor can be a better base.
                text = (work / 'shallow').read_bytes() if (work / 'shallow').exists() else b''
                check(len(text) <= MAX_BOUNDARY_BYTES, 'merge base not provable within bounds')
                edge = text.decode('ascii', 'strict').split()
                check(len(edge) <= MAX_BOUNDARY and all(re.fullmatch(OID, item) for item in edge),
                      'merge base not provable within bounds')
                if not edge:
                    return True
                stdin = ''.join(item + '\n' for item in edge) + '^' + merge_base + '\n'
                if g('rev-list', '--max-count=1', '--stdin', data=stdin.encode()):
                    return False
                # While base ancestry is truncated, an apparent root commit in the PR range
                # could be an older base ancestor whose link to merge_base was cut off.
                return not g('rev-list', '--max-parents=0', '--max-count=1', 'refs/snapshot/head', '^' + merge_base)

            g('init', '--bare', '--quiet')
            for name, value in [('core.hooksPath', '/dev/null'), ('http.followRedirects', 'false'),
                                ('protocol.allow', 'never'), ('protocol.https.allow', 'always'),
                                ('fetch.recurseSubmodules', 'false'), ('submodule.recurse', 'false')]:
                g('config', '--local', name, value)

            bases = []
            for depth in SOURCE_DEPTHS:
                fetch('+' + base_spec + ':refs/snapshot/base', depth=depth)
                if expect_base_oid is not None:
                    check(g('rev-parse', '--verify', 'refs/snapshot/base^{commit}').decode().strip() == expect_base_oid,
                          'pull request base did not match')
                fetch_head(depth)
                try:
                    bases = g('merge-base', '--all', 'refs/snapshot/base', 'refs/snapshot/head').decode().split()
                except Refused:
                    bases = []
                if bases and (len(bases) > 1 or covered(bases[0])):
                    break
                bases = []
            check(bases, 'merge base not found or not provable within bounds')
            check(len(bases) == 1, 'ambiguous merge base')
            merge_base = bases[0]
            tip = g('rev-parse', 'refs/snapshot/base').decode().strip()
            return g, merge_base, tip, compare_base

        def finish(work, g, merge_base, tip, compare_base):
            # Cross-check the shallow-history answer against the provider's full-graph answer.
            compare = self.api(f"repos/{repo}/compare/{compare_base}...{head_sha}")
            check((compare.get('merge_base_commit') or {}).get('sha') == merge_base
                  and (compare.get('base_commit') or {}).get('sha') == tip,
                  'merge base could not be verified or base moved')
            with tempfile.TemporaryFile() as ranged:
                self.git('rev-list', '--parents', '--boundary', f'--max-count={MAX_SOURCE_COMMITS + 1}',
                         'refs/snapshot/head', '^' + merge_base, cwd=work, output=ranged,
                         limit=MAX_BOUNDARY_BYTES)
                ranged.seek(0)
                listing = ranged.read(MAX_BOUNDARY_BYTES + 1)
            check(len(listing) <= MAX_BOUNDARY_BYTES, 'unsupported pull request history')
            commit_parents = {}
            boundary = set()
            for raw_line in listing.decode('ascii', 'strict').splitlines():
                parts = raw_line.split()
                check(parts, 'unsupported pull request history')
                first = parts[0]
                if first.startswith('-'):
                    oid = first[1:]
                    check(re.fullmatch(OID, oid) and all(re.fullmatch(OID, p) for p in parts[1:]),
                          'unsupported pull request history')
                    boundary.add(oid)
                else:
                    check(re.fullmatch(OID, first) and all(re.fullmatch(OID, p) for p in parts[1:])
                          and first not in commit_parents, 'unsupported pull request history')
                    commit_parents[first] = parts[1:]
            check(0 < len(commit_parents) <= MAX_SOURCE_COMMITS and len(boundary) <= MAX_BOUNDARY
                  and merge_base in boundary and head_sha in commit_parents,
                  'unsupported pull request history')
            allowed = set(commit_parents) | {merge_base}
            extra_shallow = set()
            for oid, parents in commit_parents.items():
                out_of_range = [p for p in parents if p not in allowed]
                if not out_of_range:
                    continue
                # Ordinary base-branch syncs leave fork-root PR commits whose parent(s) are
                # older boundary ancestors of merge_base. Because .git/shallow drops all
                # parents of a listed commit, only commits whose parents are all excluded
                # boundary commits can be cut without losing in-range PR ancestry or
                # exporting older base commits; mixed-parent commits fail closed.
                check(all(p in boundary for p in out_of_range) and len(out_of_range) == len(parents),
                      'unsupported pull request history')
                extra_shallow.add(oid)
            # Always cut at the merge base and any fork-root PR commits. Older ancestry is never shipped.
            shallow = [merge_base, *sorted(extra_shallow)]
            check(len(shallow) <= MAX_SOURCE_COMMITS + 1, 'unsupported pull request history')
            # Pack only the PR range and its merge base, with no older history.
            (work / 'shallow').write_text(''.join(item + '\n' for item in shallow))
            try:
                g('merge-base', '--is-ancestor', merge_base, head_sha)
            except Refused:
                raise Refused('unsupported pull request history') from None
            packed_commits = g('rev-list', f'--max-count={MAX_SOURCE_COMMITS + 2}',
                               head_sha, merge_base).decode('ascii', 'strict').split()
            check(len(packed_commits) == len(commit_parents) + 1 and set(packed_commits) == allowed
                  and g('rev-list', '--count', head_sha, '^' + merge_base).decode().strip() == str(len(commit_parents)),
                  'unsupported pull request history')
            with tempfile.TemporaryFile() as diff:
                g('diff', '--binary', '--full-index', '--no-ext-diff', '--no-textconv', '--no-renames',
                  merge_base, head_sha, output=diff)
                size, digest = diff.tell(), hashlib.sha256()
                check(0 < size <= MAX_SOURCE_DIFF, 'pull request diff empty or too large')
                diff.seek(0)
                for block in iter(lambda: diff.read(262144), b''):
                    digest.update(block)
            info = dict(repository=repo, kind='pull', number=number, head=head_sha, base=base_ref,
                        base_commit=tip, merge_base=merge_base, commits=len(commit_parents),
                        tree=g('rev-parse', head_sha + '^{tree}').decode().strip(),
                        merge_base_tree=g('rev-parse', merge_base + '^{tree}').decode().strip(),
                        diff_sha256=digest.hexdigest(), diff_bytes=size, shallow=shallow)
            g('pack-objects', '--stdout', '--revs', data=f'{head_sha}\n{merge_base}\n'.encode(), output=pack)
            check(0 < pack.tell() <= MAX_SOURCE_PACK, 'source too large')
            # The pack is released only if the PR metadata still matches the verified snapshot.
            verify_current()
            self.live()
            return dict(info, size=pack.tell())

        with tempfile.TemporaryDirectory(dir=self.root) as scratch:
            work = Path(scratch)
            try:
                g, merge_base, tip, compare_base = fetch_and_resolve(
                    work, 'refs/heads/' + base_ref, urllib.parse.quote(base_ref, safe='/'))
            except Refused as err:
                self.live()
                if not (allow_base_sha_fallback and base_sha is not None and str(err) == 'Git operation failed'):
                    raise
                merge_base = None
            if merge_base is not None and not (allow_base_sha_fallback and base_sha is not None
                                               and merge_base == head_sha):
                return finish(work, g, merge_base, tip, compare_base)

        with tempfile.TemporaryDirectory(dir=self.root) as scratch:
            work = Path(scratch)
            try:
                g, merge_base, tip, compare_base = fetch_and_resolve(
                    work, base_sha, base_sha, expect_base_oid=base_sha)
            except Refused as err:
                self.live()
                if str(err) == 'Git operation failed':
                    raise Refused('pull request objects unavailable') from None
                raise
            return finish(work, g, merge_base, tip, compare_base)

    def _read_source_pr(self, number):
        pr = self.api(f'repos/{self.repo}/pulls/{number}')
        check(isinstance(pr, dict) and pr.get('number') == number, 'invalid pull request metadata')
        state = pr.get('state')
        draft = pr.get('draft')
        merged = pr.get('merged')
        check(state in ('open', 'closed') and type(draft) is bool and type(merged) is bool,
              'invalid pull request metadata')
        if state == 'open':
            check(not merged, 'invalid pull request metadata')
        head, base = pr.get('head') or {}, pr.get('base') or {}
        head_sha = head.get('sha')
        base_ref = base.get('ref')
        base_sha = base.get('sha')
        check(isinstance(head_sha, str) and re.fullmatch(OID, head_sha)
              and isinstance(base_ref, str) and re.fullmatch(BASE_REF, base_ref, re.ASCII)
              and '..' not in base_ref and '//' not in base_ref and not base_ref.endswith(('/', '.lock'))
              and (base_sha is None or (isinstance(base_sha, str) and re.fullmatch(OID, base_sha))),
              'invalid pull request metadata')
        check((head.get('repo') or {}).get('full_name') == self.repo
              and (base.get('repo') or {}).get('full_name') == self.repo,
              'pull request must belong to the assigned repository')
        pr_state = 'merged' if merged else ('draft' if state == 'open' and draft else state)
        pin = dict(repository=self.repo, number=number, base=base_ref, head=head_sha,
                   state=pr_state, draft=draft, merged=merged)
        if base_sha is not None:
            pin['base_sha'] = base_sha
        return pin

    def source_pr(self, req, pack):
        """Read-only snapshot of an existing PR in the assigned repository, pinned for this job."""
        check(set(req) <= {'action', 'number', 'expected_sha'}, 'invalid source PR request')
        number = req.get('number')
        check(type(number) is int and 0 < number < 10**10, 'invalid source PR request')
        expected_sha = req.get('expected_sha')
        if expected_sha is not None:
            check(isinstance(expected_sha, str) and re.fullmatch(OID, expected_sha),
                  'invalid source PR request')
        if self.review_pr is not None:
            check(number == self.review_pr['number'],
                  'pull request does not match assigned review target',
                  code='policy_denied')
            if expected_sha is not None:
                check(expected_sha == self.review_pr['expected_sha'],
                      'expected commit does not match assigned review target',
                      code='head_drift')
            expected_sha = self.review_pr['expected_sha']
        existing = self.pinned_prs.get(number)
        if existing is None:
            check(len(self.pinned_prs) < MAX_SOURCES, 'too many pinned source pull requests')
            pin = self._read_source_pr(number)
            if expected_sha is not None:
                check(pin['head'] == expected_sha, 'pull request head does not match expected commit',
                      code='head_drift')
        else:
            if expected_sha is not None:
                check(existing['head'] == expected_sha, 'pull request head does not match pinned snapshot',
                      code='head_drift')
            pin = existing
            check(self._read_source_pr(number) == pin, 'pull request moved or metadata changed',
                  code='head_drift')

        def verify_current():
            check(self._read_source_pr(number) == pin, 'pull request moved or metadata changed')

        info = self._pack_pull(
            repo=self.repo,
            number=number,
            head_sha=pin['head'],
            base_ref=pin['base'],
            pack=pack,
            base_sha=pin.get('base_sha'),
            use_pr_ref=True,
            allow_base_sha_fallback=(pin['state'] in ('closed', 'merged')),
            verify_current=verify_current,
        )
        if existing is None:
            self.pinned_prs[number] = pin
        info.update(state=pin['state'], draft=pin['draft'], merged=pin['merged'],
                    pinned=(existing is not None))
        return info

    def source(self, req, pack):
        """Read-only snapshot of an operator-approved source. Never touches the publish repository."""
        check(set(req) <= {'action', 'id', 'pr'} and req.get('pr') is None, 'invalid source request')
        entry = self.sources.get(req.get('id')) if isinstance(req.get('id'), str) else None
        check(entry is not None, 'source not approved')
        repo, url = entry['repository'], self.source_url(entry['repository'])
        if 'pull' in entry:
            pull = entry['pull']

            def pull_current():
                pr = self.api(f"repos/{repo}/pulls/{pull['number']}")
                head, base = pr.get('head') or {}, pr.get('base') or {}
                check(pr.get('state') == 'open' and pr.get('number') == pull['number'] and not pr.get('merged')
                      and base.get('ref') == pull['base'] and head.get('sha') == pull['head']
                      and (head.get('repo') or {}).get('full_name') == repo
                      and (base.get('repo') or {}).get('full_name') == repo,
                      'pull request does not match the approved snapshot')

            pull_current()
            info = self._pack_pull(repo=repo, number=pull['number'], head_sha=pull['head'],
                                   base_ref=pull['base'], pack=pack, verify_current=pull_current)
            return dict(info, id=req['id'])
        # A fresh bare repository per request keeps source objects out of the signing repository.
        with tempfile.TemporaryDirectory(dir=self.root) as scratch:
            work = Path(scratch)

            def g(*args, **kw):
                return self.git(*args, cwd=work, limit=MAX_SOURCE_PACK, **kw)

            g('init', '--bare', '--quiet')
            for name, value in [('core.hooksPath', '/dev/null'), ('http.followRedirects', 'false'),
                                ('protocol.allow', 'never'), ('protocol.https.allow', 'always'),
                                ('fetch.recurseSubmodules', 'false'), ('submodule.recurse', 'false')]:
                g('config', '--local', name, value)
            commit = entry['commit']
            g('fetch', '--quiet', '--depth=1', '--no-tags', '--no-recurse-submodules', url, commit,
              remote=repo, timeout=SOURCE_TIMEOUT)
            check(g('rev-parse', '--verify', 'FETCH_HEAD^{commit}').decode().strip() == commit,
                  'source did not match the approved commit')
            info = dict(id=req['id'], repository=repo, kind='commit', commit=commit,
                        tree=g('rev-parse', commit + '^{tree}').decode().strip(), shallow=[commit])
            g('pack-objects', '--stdout', '--revs', data=(commit + '\n').encode(), output=pack)
            check(0 < pack.tell() <= MAX_SOURCE_PACK, 'source too large')
            self.live()
            return dict(info, size=pack.tell())

    def tooling_open(self, url, limit):
        """Anonymous, redirect-free request. No token, cookie or caller header is ever sent.
        `limit()` returns the seconds left under the fetch deadline and the grant, and raises
        `Refused` once either has passed. It is checked after name resolution, before connecting,
        and below HTTP parsing on every receive, so a slow drip of header bytes or chunk framing
        cannot hold the provider past either deadline."""
        parts = urllib.parse.urlsplit(url)
        check(parts.hostname and parts.scheme in ('http', 'https') and not parts.username, 'tooling input unavailable')
        port = parts.port or (443 if parts.scheme == 'https' else 80)
        sock = None
        try:
            # Name resolution cannot be interrupted here. The deadlines are rechecked after it.
            address = socket.getaddrinfo(parts.hostname, port, type=socket.SOCK_STREAM)[0]
            sock = socket.socket(address[0], address[1], address[2])
            # One budget bounds connect and the TLS handshake as a whole. The watchdog always
            # targets the live descriptor: the TCP socket until it is wrapped, then the TLS socket.
            budget = min(limit(), TOOLING_READ_SECONDS)
            cutoff = time.monotonic() + budget
            live = [sock]
            watchdog = threading.Timer(budget, lambda: _shutdown(live[0]))
            watchdog.start()
            try:
                sock.settimeout(max(budget, 0.001))
                sock.connect(address[4])
                limit()  # the grant and the fetch deadline are rechecked after connect
                if parts.scheme == 'https':
                    # wrap_socket detaches the TCP socket, so the handshake runs separately and
                    # the TLS socket is the one the watchdog and the cleanup see.
                    context = ssl.create_default_context()
                    sock = live[0] = context.wrap_socket(sock, server_hostname=parts.hostname,
                                                         do_handshake_on_connect=False)
                    left = min(limit(), cutoff - time.monotonic())
                    check(left > 0, 'tooling fetch timed out')
                    sock.settimeout(left)
                    sock.do_handshake()
            finally:
                watchdog.cancel()
                watchdog.join()  # no late shutdown can reach the socket once it is handed on
            check(cutoff - time.monotonic() > 0, 'tooling fetch timed out')
            limit()
            conn = http.client.HTTPConnection(parts.hostname, port)
            conn.sock = DeadlineSocket(sock, limit, lambda: TOOLING_READ_SECONDS)
            path = parts.path or '/'
            conn.request('GET', path + ('?' + parts.query if parts.query else ''),
                         headers={'User-Agent': 'buzz-job-git', 'Host': parts.netloc})
            reply = conn.getresponse()
        except (OSError, http.client.HTTPException, ssl.SSLError):
            if sock is not None:
                sock.close()
            # An expired deadline is reported as that. A cut at the deadline can land a hair
            # before it, so a sliver left is waited out rather than reported as the upstream.
            left = limit()
            if left < 0.05:
                time.sleep(left + 0.001)
                limit()
            raise Refused('tooling input unavailable') from None
        except Refused:
            if sock is not None:
                sock.close()
            raise
        reply.conn = conn
        return reply

    def tooling_fetch(self, url, digest, limit, out, deadline):
        check(urllib.parse.urlsplit(url).scheme == TOOLING_SCHEME, 'tooling input unavailable')

        def remaining():
            check(self.expires - time.time() > 0, 'job grant expired')
            left = deadline - time.monotonic()
            check(left > 0, 'tooling fetch timed out')
            return min(left, self.expires - time.time())

        reply = self.tooling_open(url, remaining)
        with contextlib.closing(reply.conn), reply:
            check(getattr(reply, 'status', 200) == 200, 'tooling input unavailable')
            length = reply.headers.get('Content-Length')
            check(length is None or (length.isdecimal() and 0 < int(length) <= limit), 'tooling input too large')
            hasher, size = hashlib.sha256(), 0
            while True:
                # Each receive may wait no longer than the fetch deadline and grant expiry
                # allow, so a stall after a slow drip cannot outlive either.
                remaining()
                try:
                    # One receive at a time, so the deadline is rechecked even for a slow drip.
                    block = reply.read1(min(65536, limit + 1 - size))
                except (OSError, TimeoutError, http.client.HTTPException):
                    # A receive cut at the deadline or expiry is reported as that, not as the upstream.
                    check(self.expires - time.time() > 0.05, 'job grant expired')
                    check(deadline - time.monotonic() > 0.05, 'tooling fetch timed out')
                    raise Refused('tooling input unavailable') from None
                if not block:
                    break
                size += len(block)
                check(size <= limit, 'tooling input too large')
                hasher.update(block)
                out.write(block)
            # A short body is a partial transfer when the upstream declared a length.
            check(size > 0 and (length is None or int(length) == size), 'tooling transfer incomplete')
        check(hasher.hexdigest() == digest, 'tooling input checksum mismatch')
        return size

    def tooling_deliver(self, req, pack):
        """Release the two pinned inputs to this isolated job. The provider only fetches and hashes."""
        check(set(req) <= {'action', 'id', 'pr'} and req.get('pr') is None and req.get('id') == TOOLING_ID
              and self.tooling, 'tooling not approved')
        deadline = time.monotonic() + TOOLING_FETCH_SECONDS
        files = []
        with tempfile.TemporaryDirectory(dir=self.root) as scratch:
            for name, url, digest, limit in TOOLING_FILES:
                path = Path(scratch) / name
                with path.open('xb') as out:
                    size = self.tooling_fetch(url, digest, limit, out, deadline)
                files.append((path, dict(name=name, size=size, sha256=digest)))
            # Verify again from the stored bytes immediately before release.
            for path, meta in files:
                hasher = hashlib.sha256()
                with path.open('rb') as stored:
                    for block in iter(lambda: stored.read(262144), b''):
                        self.live()
                        hasher.update(block)
                check(hasher.hexdigest() == meta['sha256'], 'tooling input checksum mismatch')
                with path.open('rb') as stored:
                    shutil.copyfileobj(stored, pack)
        self.live()
        return dict(id=TOOLING_ID, files=[meta for _, meta in files], size=pack.tell())

    def _write_lease_mode(self):
        if self.read_only:
            return 'read_only'
        if self.workflow_proposal_only:
            return 'workflow_proposal_only'
        if self.workflow_draft is not None:
            return 'workflow_draft'
        if self.parent_pr is not None:
            return 'stacked_child'
        if self.repair is not None:
            return 'repair'
        if self.revision is not None or self.allow_open_revision:
            return 'open_revision'
        return 'draft_only'

    def _status_payload(self, number, parent_info, target_base):
        """Build authoritative, strictly read-only PR status and permitted-actions metadata."""
        observed_at = _utc_now_iso()
        lease_mode = self._write_lease_mode()
        write_lease = {
            'mode': lease_mode,
            'active': not self.read_only and not self.workflow_proposal_only,
            'expires_at': _format_expiry(self.expires),
        }
        if self.revision is not None:
            write_lease['assigned_pr'] = self.revision['number']
            write_lease['assigned_branch'] = self.revision['branch']
            write_lease['expected_head'] = self.revision_head
        elif self.repair is not None:
            write_lease['assigned_pr'] = self.repair['number']
            write_lease['assigned_branch'] = self.repair['branch']
            write_lease['expected_head'] = self.repair['head']
        elif self.review_pr is not None:
            write_lease['assigned_pr'] = self.review_pr['number']
            write_lease['expected_head'] = self.review_pr['expected_sha']

        if self.workflow_proposal_only:
            permitted = ['status', 'checkout', 'propose_workflow']
            denied = {
                'publish': {
                    'code': 'proposal_only',
                    'reason': 'workflow proposal-only sandbox cannot sign, push, or publish',
                },
            }
            return dict(
                branch=self.branch,
                repository=self.repo,
                base=self.base,
                pinned_base=self.workflow_proposal['base'],
                write_lease=write_lease,
                permitted_actions=sorted(permitted),
                denied_actions=denied,
                observed_at=observed_at,
                observation_source='controller_lease',
            )

        permitted = ['status', 'source_pr']
        denied = {}
        if self.sources:
            permitted.append('source')
        if self.tooling:
            permitted.append('tooling')

        if number is None:
            info = dict(
                branch=self.branch,
                repository=self.repo,
                base=self.base,
                write_lease=write_lease,
                observed_at=observed_at,
                observation_source='controller_lease',
            )
            if parent_info is not None:
                info.update(target_base=target_base, parent_pr=dict(parent_info))
            if self.read_only:
                denied['checkout'] = {'code': 'read_only_sandbox', 'reason': 'read-only review sandbox cannot create writable checkouts'}
                denied['publish'] = {'code': 'read_only_sandbox', 'reason': 'read-only review sandbox cannot publish or modify branches'}
            elif self.revision is not None:
                denied['checkout'] = {'code': 'revision_pr_required', 'reason': f"pass --pr {self.revision['number']} for the assigned revision"}
                denied['publish'] = {'code': 'revision_pr_required', 'reason': f"pass --pr {self.revision['number']} for the assigned revision"}
            elif self.workflow_draft is not None and self._workflow_draft_used:
                permitted.append('checkout')
                denied['publish'] = {'code': 'policy_denied', 'reason': 'workflow draft scope already used'}
            else:
                permitted.extend(['checkout', 'publish'])
            if self.revision is not None:
                info['revision_assignment'] = {
                    'number': self.revision['number'],
                    'branch': self.revision['branch'],
                    'expected_head': self.revision_head,
                    'head_matches': None,
                }
            elif self.review_pr is not None:
                info['review_assignment'] = {
                    'number': self.review_pr['number'],
                    'expected_head': self.review_pr['expected_sha'],
                    'head_matches': None,
                }
            info['permitted_actions'] = sorted(permitted)
            info['denied_actions'] = denied
            return info

        check(type(number) is int and 0 < number < 10**10, 'invalid pull request number', code='invalid_request')
        if self.review_pr is not None:
            check(number == self.review_pr['number'],
                  'pull request does not match assigned review target',
                  code='policy_denied')
        pr = self.api(f'repos/{self.repo}/pulls/{number}')
        check(isinstance(pr, dict) and pr.get('number') == number, 'invalid pull request metadata', code='github_denied')
        head_obj = pr.get('head') or {}
        base_obj = pr.get('base') or {}
        head_repo = (head_obj.get('repo') or {}).get('full_name')
        base_repo_obj = base_obj.get('repo')
        base_repo = (base_repo_obj or {}).get('full_name') if base_repo_obj is not None else self.repo
        check(head_repo == self.repo and base_repo == self.repo,
              'pull request must belong to the assigned repository', code='repository_mismatch')

        raw_state = pr.get('state')
        merged = bool(pr.get('merged', False))
        pr_state = 'merged' if merged else (raw_state if raw_state in ('open', 'closed') else 'unknown')
        draft = pr.get('draft') if type(pr.get('draft')) is bool else 'unknown'
        head_branch = head_obj.get('ref')
        observed_head = head_obj.get('sha')
        base_branch = base_obj.get('ref')
        base_sha = base_obj.get('sha') if isinstance(base_obj.get('sha'), str) and re.fullmatch(OID, base_obj['sha']) else None
        check(isinstance(observed_head, str) and re.fullmatch(OID, observed_head),
              'invalid pull request metadata', code='github_denied')

        expected_head = None
        if self.revision is not None and self.revision['number'] == number:
            expected_head = self.revision_head
        elif self.repair is not None and self.repair['number'] == number:
            expected_head = self.repair['head']
        elif self.review_pr is not None and self.review_pr['number'] == number:
            expected_head = self.review_pr['expected_sha']
        head_matches = (observed_head == expected_head) if expected_head is not None else None

        if 'auto_merge' in pr:
            auto_merge = pr['auto_merge'] is not None
        else:
            auto_merge = 'unknown'

        raw_labels = pr.get('labels')
        if isinstance(raw_labels, list):
            labels = sorted(
                lbl['name'] for lbl in raw_labels
                if isinstance(lbl, dict) and isinstance(lbl.get('name'), str)
            )
        else:
            labels = None

        mergeable_state = pr.get('mergeable_state') if isinstance(pr.get('mergeable_state'), str) else 'unknown'

        write_denial = None
        if self.read_only:
            write_denial = ('read_only_sandbox', 'read-only review sandbox cannot modify or publish PRs')
        elif self.workflow_draft is not None:
            write_denial = ('policy_denied', 'workflow draft is limited to a single new draft PR')
        elif parent_info is not None and number == parent_info['number']:
            write_denial = ('policy_denied', 'cannot target parent pull request')
        elif self.revision is not None and number != self.revision['number']:
            write_denial = ('policy_denied', f"sandbox is bound to PR #{self.revision['number']}, not #{number}")
        elif pr_state != 'open' or merged:
            write_denial = ('pr_not_open', f'pull request is {pr_state}')
        elif base_branch != target_base:
            write_denial = ('base_mismatch', f"PR targets `{base_branch}`, expected `{target_base}`")
        elif head_branch == target_base or not isinstance(head_branch, str) or not re.fullmatch(BRANCH, head_branch):
            write_denial = ('policy_denied', 'PR head branch is not controller-owned (`order-up/*`)')
        elif draft is not True and not (parent_info is None and self.allow_open_revision and draft is False):
            write_denial = ('not_draft', 'sandbox only writes to draft pull requests unless open revision is authorized')
        elif (not (draft is True and self.revision is None and parent_info is None)) and head_branch != self.branch:
            write_denial = ('branch_mismatch', f"PR head branch `{head_branch}` does not match assigned branch `{self.branch}`")
        elif expected_head is not None and observed_head != expected_head:
            write_denial = ('head_drift', 'PR head changed from assigned revision; request a fresh revision')
        else:
            actor_id = (self.api('user') or {}).get('id')
            pr_author_id = (pr.get('user') or {}).get('id')
            if pr_author_id != actor_id:
                write_denial = ('not_pr_author', 'pull request is owned by a different GitHub user')

        if write_denial is None:
            permitted.extend(['checkout', 'publish'])
        else:
            code, reason = write_denial
            if not self.read_only:
                raise Refused(
                    reason,
                    code=code,
                    extra={
                        'expected_head': expected_head,
                        'observed_head': observed_head,
                    },
                )
            denied['checkout'] = {'code': code, 'reason': reason}
            denied['publish'] = {'code': code, 'reason': reason}

        info = dict(
            branch=head_branch,
            repository=self.repo,
            base=self.base,
            base_branch=base_branch,
            base_sha=base_sha,
            pr_number=number,
            pr_url=f'https://github.com/{self.repo}/pull/{number}',
            state=pr_state,
            draft=draft,
            merged=merged,
            head=observed_head,
            observed_head=observed_head,
            expected_head=expected_head,
            head_matches=head_matches,
            auto_merge=auto_merge,
            labels=labels,
            mergeable_state=mergeable_state,
            write_lease=write_lease,
            permitted_actions=sorted(permitted),
            denied_actions=denied,
            observed_at=observed_at,
            observation_source='github_api',
        )
        if parent_info is not None:
            info.update(target_base=target_base, parent_pr=dict(parent_info))
        if self.revision is not None:
            info['revision_assignment'] = {
                'number': self.revision['number'],
                'branch': self.revision['branch'],
                'expected_head': self.revision_head,
                'head_matches': head_matches,
            }
        return info

    def _remote_branch_oid(self, branch):
        try:
            out = self.git('ls-remote', '--heads', self.url, 'refs/heads/' + branch, remote=True, timeout=30)
        except Refused:
            return None
        for line in out.decode('ascii', 'ignore').splitlines():
            parts = line.split()
            if len(parts) == 2 and parts[1] == 'refs/heads/' + branch and re.fullmatch(OID, parts[0]):
                return parts[0]
        return None

    def dispatch(self, req, patch, pack):
        self.live()
        action = req['action']
        if self.workflow_proposal_only:
            check(action in ('status', 'checkout', 'propose_workflow'),
                  'workflow proposal-only sandbox cannot sign, push, publish, or access privileged tools',
                  code='proposal_only')
            check(req.get('pr') is None,
                  'workflow proposal-only sandbox cannot target pull requests',
                  code='proposal_only')
        if action == 'source':
            return self.source(req, pack)
        if action == 'source_pr':
            return self.source_pr(req, pack)
        if action == 'tooling':
            return self.tooling_deliver(req, pack)
        check('id' not in req and 'number' not in req and 'expected_sha' not in req
              and 'workflow_draft' not in req and 'workflow_proposal' not in req
              and 'parent_pr' not in req and 'handoff' not in req
              and 'staging_dir' not in req and 'proposal_dir' not in req
              and 'private_artifact_dir' not in req and 'destination_dir' not in req,
              'request refused')
        if action == 'propose_workflow':
            return self.propose_workflow(req, patch)
        number = req.get('pr')
        if self.workflow_draft is not None:
            check(number is None, 'workflow draft is limited to a single new draft PR')
        if self.revision is not None and (number is not None or action != 'status'):
            check(number == self.revision['number'], 'expected the assigned revision PR')
        parent_info = self.resolve_parent_pr() if self.parent_pr is not None else None
        target_base = parent_info['branch'] if parent_info is not None else self.base
        if parent_info is not None and number is not None:
            check(number != parent_info['number'], 'cannot target parent pull request')
        if action == 'status':
            info = self._status_payload(number, parent_info, target_base)
            if self.sources:
                info = dict(info, sources=sorted(self.sources))
            if self.pinned_prs:
                info = dict(info, source_prs={str(n): dict(p) for n, p in sorted(self.pinned_prs.items())})
            if self.workflow_draft is not None:
                info = dict(info, workflow_draft={
                    'path': self.workflow_draft['path'],
                    'base': self.workflow_draft['base'],
                    'merge_mode': self.workflow_draft['merge_mode'],
                })
            if self.workflow_proposal is not None:
                info = dict(info, workflow_proposal={
                    'enabled': True,
                    'proposal_only': True,
                    'base': self.workflow_proposal['base'],
                    'paths': list(self.workflow_proposal['paths']),
                    'approved_workflows': sorted(self.workflow_proposal['approved_workflows']),
                    'approved_ci_tests': sorted(self.workflow_proposal['approved_ci_tests']),
                    'expires_at': self.workflow_proposal['expires_at'],
                })
            return dict(info, tooling=[TOOLING_ID]) if self.tooling else info
        if self.workflow_proposal_only:
            check(action == 'checkout',
                  'workflow proposal-only sandbox cannot sign, push, or publish',
                  code='proposal_only')
            head = self.fetch_pinned_base(self.workflow_proposal['base'])
            self.git('pack-objects', '--stdout', '--revs', data=(head + '\n').encode(), output=pack)
            self.live()
            check(0 < pack.tell() <= MAX_PACK, 'checkout too large')
            return dict(branch=self.branch, repository=self.repo, base=self.base,
                        head=head, source=self.base, size=pack.tell())
        check(action in ('checkout', 'publish'))
        check(not self.read_only, 'read-only sandbox cannot modify or publish branches',
              code='read_only_sandbox')
        branch, parent = self.pull(number) if number is not None else (self.branch, None)
        if self.revision is not None and number is not None:
            # Pin the start of each update to the live expected tip for this revision.
            # confirm_push must verify this helper's signed child before the tip advances.
            check(parent == self.revision_head, 'revision head changed; request a fresh revision',
                  code='head_drift')
        if action == 'publish' and self.repair is not None:
            check(number == self.repair['number'] and branch == self.repair['branch']
                  and parent == self.repair['head'], 'expected the original rejected draft and head',
                  code='head_drift')
        info = dict(branch=branch, repository=self.repo, base=self.base)
        if parent_info is not None:
            info.update(target_base=target_base, parent_pr=dict(parent_info))
        if number is not None:
            info.update(pr_url=f'https://github.com/{self.repo}/pull/{number}', head=parent)
        if action == 'publish' and self.workflow_draft is not None:
            check(not self._workflow_draft_used, 'workflow draft scope already used')
            check(time.time() < self.workflow_draft['expires'], 'workflow draft scope expired',
                  code='grant_expired')
        source = branch if number is not None else target_base
        head = self.fetch(source)
        if parent_info is not None and number is None:
            check(head == parent_info['head'], 'parent pull request head moved', code='head_drift')
        check(parent is None or parent == head, 'draft branch moved', code='head_drift')
        if action == 'checkout':
            if parent_info is not None:
                self._verify_parent_ancestry(
                    parent_info,
                    child_branch=branch if number is not None else None,
                    child_head=parent,
                )
                check(self.resolve_parent_pr() == parent_info, 'parent pull request moved or changed',
                      code='head_drift')
            self.git('pack-objects', '--stdout', '--revs', data=(head + '\n').encode(), output=pack)
            self.live()
            check(0 < pack.tell() <= MAX_PACK, 'checkout too large')
            return dict(info, head=head, source=source, size=pack.tell())
        check(req['parent'] == head, 'source moved, check out again and reapply changes',
              code='stale_head')
        if self.workflow_draft is not None:
            check(head == self.workflow_draft['base'], 'workflow draft base moved', code='head_drift')
        default_tip = (self._verify_parent_ancestry(
            parent_info,
            child_branch=branch if number is not None else None,
            child_head=parent,
        ) if parent_info is not None else None)
        signed = self.commit(head, req, patch, default_tip=default_tip)
        # Re-check eligibility after preparing the commit. Never rewrite history, even on retries.
        if parent_info is not None:
            check(self.resolve_parent_pr() == parent_info, 'parent pull request moved or changed',
                  code='head_drift')
            reverified_default = self._verify_parent_ancestry(
                parent_info,
                child_branch=branch if number is not None else None,
                child_head=parent,
            )
            check(reverified_default == default_tip, 'default branch moved during publish',
                  code='head_drift')
            check(branch == self.branch and branch != target_base and branch != self.base,
                  'refusing to push to parent or default branch')
        if number is not None:
            check(self.pull(number) == (branch, head), 'draft branch moved', code='head_drift')
        else:
            check(not self.git('ls-remote', '--heads', self.url, 'refs/heads/' + branch, remote=True),
                  'run branch already exists')
        if self.workflow_draft is not None:
            self.live()
            check(not self._workflow_draft_used, 'workflow draft scope already used')
            check(time.time() < self.workflow_draft['expires'], 'workflow draft scope expired',
                  code='grant_expired')
            self._workflow_draft_used = True
        ref = 'refs/heads/' + branch
        # A revision or stacked child update is a direct child of the pinned head.
        # Require that exact old value at the remote too, including if a merge deleted the ref.
        lease = (['--force-with-lease=' + ref + ':' + head]
                 if (self.revision is not None or (parent_info is not None and number is not None))
                 else [])
        try:
            self.git('push', '--quiet', *lease, self.url, signed + ':' + ref, remote=True)
        except Refused as push_err:
            # Before reporting failure on an ambiguous push (timeout or dropped connection),
            # check whether the exact signed commit already landed on the remote branch.
            landed_oid = self._remote_branch_oid(branch)
            if landed_oid != signed:
                raise Refused(
                    str(push_err),
                    code=push_err.code,
                    retryable=push_err.retryable,
                    extra={'push_confirmed': False},
                ) from None
        if number is None:
            try:
                created = self.api(f'repos/{self.repo}/pulls', dict(head=branch, base=target_base,
                                   draft=True, title=req['message'].splitlines()[0], body=req['body']))
                number = created['number']
            except Exception:
                raise Refused('signed branch pushed, draft creation failed',
                              code='github_denied', retryable=True,
                              extra={'push_confirmed': True, 'head': signed}) from None
        self.confirm_push(number, branch, parent, signed)
        if self.revision is not None:
            self.revision_head = signed
        return dict(info, status='done', head=signed, pr_url=f'https://github.com/{self.repo}/pull/{number}')

    def confirm_push(self, number, branch, parent, signed):
        # GitHub can still serve the previous draft head just after a push.
        # Recheck only that exact state. Never repeat the push or draft creation.
        current = self.pull(number)
        for delay in (0.5, 1, 2):
            if current != (branch, parent):
                break
            time.sleep(delay)
            current = self.pull(number)
        check(current == (branch, signed), 'draft head did not match push')

    def propose_workflow(self, req, patch):
        """Phase 1: validate a bounded workflow candidate patch and retain it privately.

        Requires distinct operator opt-in (`workflow_proposal`). Uses NO GitHub or AWS
        credentials, performs NO commit signing, and performs NO push or PR creation.
        Returns only metadata and a proposal reference for independent owner review.
        """
        check(self.workflow_proposal_only and self.workflow_proposal is not None,
              'workflow proposals require distinct operator opt-in',
              code='operator_opt_in_required')
        check(not self.read_only, 'read-only sandbox cannot submit workflow proposals',
              code='read_only_sandbox')
        check(time.time() < self.workflow_proposal['expires_at'],
              'workflow proposal scope expired', code='grant_expired')
        check(req.get('pr') is None, 'workflow proposal cannot target an existing PR')
        check(set(req) <= {'action', 'parent', 'tree', 'length', 'pr'},
              'unsupported workflow proposal request fields')
        check(0 < len(patch) <= MAX_PATCH, 'workflow proposal patch empty or too large')
        parent = req.get('parent')
        req_tree = req.get('tree')
        check(isinstance(parent, str) and re.fullmatch(OID, parent), 'invalid proposal parent')
        check(isinstance(req_tree, str) and re.fullmatch(OID, req_tree), 'invalid proposal tree')
        check(parent == self.workflow_proposal['base'], 'workflow proposal base moved', code='base_drift')
        wp_mod = _load_workflow_publisher()
        self.git('cat-file', '-e', parent + '^{commit}')
        self.git('read-tree', parent)
        self.git('apply', '--cached', '--binary', '--whitespace=nowarn', '-', data=patch)
        tree = self.git('write-tree').decode('ascii').strip()
        check(tree == req_tree, 'staged candidate tree did not match', code='tree_mismatch')
        try:
            status, paths, reviews = wp_mod.evaluate_candidate_proposal(
                self.git,
                base_oid=parent,
                candidate_tree=tree,
                approved_workflows=self.workflow_proposal['approved_workflows'],
                approved_ci_tests=self.workflow_proposal['approved_ci_tests'],
            )
            if status == wp_mod.PROPOSAL_STATUS_REVIEW_ONLY:
                review_store = wp_mod.ReviewOnlyProposalStore(self.review_only_proposal_dir)
                retained = review_store.retain(
                    repository=self.repo,
                    base_ref=self.base,
                    base=parent,
                    branch=self.branch,
                    run=self.run_id or '',
                    paths=paths,
                    candidate_tree=tree,
                    patch_bytes=patch,
                    reviews=reviews,
                    attempt=self.attempt,
                )
                if self.review_only_stager is not None:
                    self.review_only_stager.stage_from_store(review_store, retained['proposal_id'])
                return retained
            store = wp_mod.ProposalStore(self.proposal_dir)
            retained = store.retain(
                repository=self.repo,
                base_ref=self.base,
                base=parent,
                branch=self.branch,
                run=self.run_id or '',
                paths=paths,
                candidate_tree=tree,
                patch_bytes=patch,
                reviews=reviews,
                attempt=self.attempt,
            )
            if self.handoff_stager is not None:
                self.handoff_stager.stage_from_store(store, retained['proposal_id'])
            return retained
        except wp_mod.PublisherRefusal as err:
            raise Refused(str(err), code=err.category.value, retryable=err.retryable,
                          extra=err.extra) from None

    def _check_workflow_case_collisions(self, tree, target_path):
        top = self.git('ls-tree', '-z', '--name-only', tree)
        for name in top.split(b'\0'):
            if name and name.lower() == b'.github':
                check(name == b'.github', 'ambiguous workflow path')
        github_entries = self.git('ls-tree', '-z', '--name-only', tree, '--', '.github/')
        for name in github_entries.split(b'\0'):
            if name and name.lower() == b'.github/workflows':
                check(name == b'.github/workflows', 'ambiguous workflow path')
        wf_entries = self.git('ls-tree', '-z', '--name-only', tree, '--', '.github/workflows/')
        target_lower = target_path.lower().encode('ascii')
        target_exact = target_path.encode('ascii')
        for name in wf_entries.split(b'\0'):
            if name and name.lower() == target_lower:
                check(name == target_exact, 'ambiguous workflow path')

    def check_workflow_draft(self, head, tree):
        wf = self.workflow_draft
        check(wf is not None, 'workflow draft not authorized')
        check(not self._workflow_draft_used, 'workflow draft scope already used')
        check(time.time() < wf['expires'], 'workflow draft scope expired')
        check(head == wf['base'], 'workflow draft base moved')
        raw = self.git('diff-tree', '--no-renames', '--raw', '-r', '-z', wf['base'], tree)
        parts = raw.split(b'\0')
        check(len(parts) == 3 and parts[2] == b'', 'workflow draft must change only the authorized workflow path')
        match = re.fullmatch(rb':([0-7]{6}) ([0-7]{6}) ([0-9a-f]{40}) ([0-9a-f]{40}) ([A-Z])', parts[0])
        check(match is not None, 'unsupported workflow draft diff')
        old_mode, new_mode, old_oid, new_oid, status = match.groups()
        check(parts[1] == wf['path'].encode('ascii'), 'workflow draft path mismatch')
        if status == b'A':
            check(old_mode == b'000000' and new_mode == b'100644' and old_oid == b'0' * 40,
                  'workflow draft must be a regular 100644 file')
        elif status == b'M':
            check(old_mode == b'100644' and new_mode == b'100644' and old_oid != new_oid,
                  'workflow draft must be a regular 100644 file without mode change')
        else:
            raise Refused('workflow draft only allows regular file addition or update')
        self._check_workflow_case_collisions(tree, wf['path'])
        oid_str = new_oid.decode('ascii')
        size_text = self.git('cat-file', '-s', oid_str).decode('ascii').strip()
        check(size_text.isdecimal() and 0 < int(size_text) <= MAX_WORKFLOW_BYTES,
              'workflow draft content empty or too large')
        blob = self.git('cat-file', 'blob', oid_str)
        check(0 < len(blob) <= MAX_WORKFLOW_BYTES
              and hashlib.sha256(blob).hexdigest() == wf['content_sha256'],
              'workflow draft content mismatch')
        template_path = wf.get('template_path')
        if template_path is not None:
            tpl_listing = self.git('ls-tree', '-z', wf['base'], '--', template_path)
            tpl_parts = tpl_listing.split(b'\0')
            check(len(tpl_parts) == 2 and tpl_parts[1] == b'', 'workflow draft template missing in base')
            tpl_match = re.fullmatch(rb'100644 blob ([0-9a-f]{40})\t(.+)', tpl_parts[0])
            check(tpl_match is not None and tpl_match[2] == template_path.encode('ascii'),
                  'workflow draft template must be a regular 100644 file in base')
            tpl_oid = tpl_match[1].decode('ascii')
            check(tpl_oid == oid_str, 'workflow draft content does not match base template')
            tpl_blob = self.git('cat-file', 'blob', tpl_oid)
            check(tpl_blob == blob, 'workflow draft content does not match base template')

    def check_policy(self, head, tree):
        if self.policy_base is None:
            return
        # A draft checkout is shallow. Compare the entire proposed tree to the
        # controller base so a follow-up can restore a previously rejected edit.
        if head != self.policy_base:
            self.git('fetch', '--quiet', '--depth=1', '--no-tags', self.url, self.policy_base, remote=True)
        allowed_workflow = self.workflow_draft['path'].encode('ascii') if self.workflow_draft is not None else None
        changed = self.git('diff-tree', '--no-renames', '--name-only', '-r', '-z', self.policy_base, tree)
        for path in changed.split(b'\0'):
            if not path:
                continue
            if allowed_workflow is not None and path == allowed_workflow:
                continue
            if path.endswith(b'/AGENTS.md') or path == b'AGENTS.md':
                raise Refused('protected AGENTS.md change; restore agent instructions to the Order Up base',
                              code='protected_path')
            check(not any(path == rule or path.startswith(rule + b'/') for rule in self.protected),
                  'protected policy change; compare the staged tree with the Order Up base',
                  code='protected_path')

    def commit(self, head, req, patch, *, default_tip=None):
        check(not self.workflow_proposal_only,
              'workflow proposal-only sandbox cannot sign or commit',
              code='proposal_only')
        message = req['message']
        check(isinstance(message, str) and 0 < len(message.strip()) <= 4096
              and 0 < len(message.splitlines()[0].strip()) <= 200 and '\0' not in message)
        check(isinstance(req['body'], str) and len(req['body']) <= MAX_BODY)
        check(0 < len(patch) <= MAX_PATCH and re.fullmatch(OID, req['tree']))
        self.git('read-tree', head)
        self.git('apply', '--cached', '--binary', '--whitespace=nowarn', '-', data=patch)
        tree = self.git('write-tree').decode().strip()
        check(tree == req['tree'], 'staged tree did not match')
        if self.workflow_draft is not None:
            self.check_workflow_draft(head, tree)
        else:
            changed = self.git('diff-tree', '--no-renames', '--name-only', '-r', '-z', head, tree)
            check(changed and not any(p.lower().startswith((b'.github/workflows/', b'.gitmodules'))
                                      for p in changed.split(b'\0')),
                  'empty or restricted changes', code='protected_path')
            if default_tip is not None:
                if default_tip != head:
                    self.git('fetch', '--quiet', '--depth=1', '--no-tags', self.url, default_tip, remote=True)
                from_default = self.git('diff-tree', '--no-renames', '--name-only', '-r', '-z', default_tip, tree)
                check(not any(p.lower().startswith((b'.github/workflows/', b'.gitmodules'))
                              for p in from_default.split(b'\0')),
                      'empty or restricted changes', code='protected_path')
        self.check_policy(head, tree)
        signer = self.git('var', 'GIT_COMMITTER_IDENT').decode().rsplit(' ', 2)[0]
        body = message.strip() + '\n\nSigned-off-by: ' + signer + '\n'
        try:
            return self.git('commit-tree', '-S', tree, '-p', head, data=body.encode()).decode().strip()
        except Refused as err:
            if err.code == 'timeout':
                raise
            raise Refused('commit signing unavailable', code='signing_unavailable', retryable=True) from None


def _load_workflow_publisher():
    module_path = Path(__file__).resolve().parent / 'workflow_publisher.py'
    spec = importlib.util.spec_from_file_location('workflow_publisher', module_path)
    check(spec is not None and spec.loader is not None, 'workflow publisher module unavailable')
    mod = importlib.util.module_from_spec(spec)
    sys.modules['workflow_publisher'] = mod
    spec.loader.exec_module(mod)
    return mod


def parse_parent_pr(raw):
    """Validate a controller-pinned parent PR for draft-only stacked child branches."""
    if raw is None:
        return None
    check(isinstance(raw, dict) and set(raw) == {'number', 'expected_sha'}, 'invalid parent PR scope')
    number, expected_sha = raw['number'], raw['expected_sha']
    check(type(number) is int and 0 < number < 10**10
          and isinstance(expected_sha, str) and re.fullmatch(OID, expected_sha),
          'invalid parent PR scope')
    return {'number': number, 'expected_sha': expected_sha}


def parse_review_pr(raw):
    """Validate a controller-pinned pull request for an isolated read-only review job."""
    if raw is None:
        return None
    check(isinstance(raw, dict) and set(raw) == {'number', 'expected_sha'}, 'invalid review PR scope')
    number, expected_sha = raw['number'], raw['expected_sha']
    check(type(number) is int and 0 < number < 10**10
          and isinstance(expected_sha, str) and re.fullmatch(OID, expected_sha),
          'invalid review PR scope')
    return {'number': number, 'expected_sha': expected_sha}


def _valid_template_path(path):
    if not (isinstance(path, str) and re.fullmatch(TEMPLATE_PATH, path, re.ASCII)):
        return False
    if path.startswith('/') or path.endswith('/') or '//' in path:
        return False
    parts = path.split('/')
    if any(part in ('', '.', '..') for part in parts):
        return False
    return parts[0].lower() not in ('.git', '.github', '.gitmodules')


def parse_workflow_draft(raw, *, repo, base_ref, branch, expires, policy_base=None):
    """Validate an owner-authorized, single-draft workflow scope. Absent means denied."""
    if raw is None:
        return None
    check(isinstance(raw, dict), 'invalid workflow draft scope')
    required = {'repository', 'base_ref', 'base', 'path', 'content_sha256',
                'run', 'branch', 'owner', 'expires', 'merge_mode'}
    optional = {'template_path'}
    check(required <= set(raw) <= required | optional, 'invalid workflow draft scope')
    check(isinstance(raw['repository'], str) and re.fullmatch(REPO, raw['repository'], re.ASCII)
          and not any(part in ('.', '..') for part in raw['repository'].split('/'))
          and raw['repository'] == repo, 'workflow draft repository mismatch')
    check(isinstance(raw['base_ref'], str) and re.fullmatch(BASE_REF, raw['base_ref'], re.ASCII)
          and '..' not in raw['base_ref'] and '//' not in raw['base_ref']
          and not raw['base_ref'].endswith(('/', '.lock'))
          and raw['base_ref'] == base_ref, 'workflow draft base ref mismatch')
    check(isinstance(raw['base'], str) and re.fullmatch(OID, raw['base']),
          'invalid workflow draft base')
    if policy_base is not None:
        check(raw['base'] == policy_base, 'workflow draft base does not match publish policy')
    path = raw['path']
    check(isinstance(path, str) and '..' not in path and re.fullmatch(WORKFLOW_PATH, path, re.ASCII),
          'invalid workflow draft path')
    check(isinstance(raw['content_sha256'], str) and re.fullmatch(SHA256, raw['content_sha256']),
          'invalid workflow draft content digest')
    check(isinstance(raw['run'], str) and re.fullmatch(RUN_ID, raw['run']),
          'invalid workflow draft run')
    expected_branch = f"order-up/pa-{raw['run'][:8]}-{raw['run'][:8]}"
    check(isinstance(raw['branch'], str) and re.fullmatch(BRANCH, raw['branch'])
          and raw['branch'] == branch and raw['branch'] == expected_branch,
          'workflow draft branch mismatch')
    check(isinstance(raw['owner'], str) and re.fullmatch(PUBKEY, raw['owner']),
          'invalid workflow draft owner')
    check(type(raw['expires']) is int and 0 < raw['expires'] <= expires,
          'invalid workflow draft expiry')
    check(raw['merge_mode'] == WORKFLOW_MERGE_MODE, 'unsupported workflow draft merge mode')
    parsed = {
        'repository': raw['repository'],
        'base_ref': raw['base_ref'],
        'base': raw['base'],
        'path': path,
        'content_sha256': raw['content_sha256'],
        'run': raw['run'],
        'branch': raw['branch'],
        'owner': raw['owner'],
        'expires': raw['expires'],
        'merge_mode': raw['merge_mode'],
    }
    if 'template_path' in raw:
        tpl = raw['template_path']
        check(_valid_template_path(tpl) and tpl != path, 'invalid workflow draft template path')
        parsed['template_path'] = tpl
    return parsed


def parse_sources(raw):
    """Operator policy only. Anything not listed exactly is denied."""
    if raw is None:
        return {}
    check(isinstance(raw, dict) and len(raw) <= MAX_SOURCES, 'invalid source policy')
    parsed = {}
    for sid, entry in raw.items():
        check(isinstance(sid, str) and re.fullmatch(SOURCE_ID, sid, re.ASCII) and isinstance(entry, dict),
              'invalid source policy')
        repo = entry.get('repository')
        check(isinstance(repo, str) and re.fullmatch(REPO, repo, re.ASCII)
              and not any(part in ('.', '..') for part in repo.split('/')), 'invalid source policy')
        if set(entry) == {'repository', 'commit'}:
            check(isinstance(entry['commit'], str) and re.fullmatch(OID, entry['commit']), 'invalid source policy')
        else:
            pull = entry.get('pull')
            check(set(entry) == {'repository', 'pull'} and isinstance(pull, dict)
                  and set(pull) == {'number', 'head', 'base'} and type(pull['number']) is int
                  and 0 < pull['number'] < 10**10 and isinstance(pull['head'], str)
                  and re.fullmatch(OID, pull['head']) and isinstance(pull['base'], str)
                  and re.fullmatch(BASE_REF, pull['base'], re.ASCII) and '..' not in pull['base']
                  and '//' not in pull['base'] and not pull['base'].endswith(('/', '.lock')), 'invalid source policy')
        parsed[sid] = entry
    return parsed


def peer(conn, expected):
    _, uid, _ = struct.unpack('3i', conn.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
    check(uid == expected, 'unexpected socket peer')


def receive(stream):
    line = stream.readline(MAX_HEADER + 1)
    check(len(line) <= MAX_HEADER and line.endswith(b'\n'))
    return json.loads(line)


def send(stream, obj):
    stream.write(json.dumps(obj).encode() + b'\n')
    stream.flush()


def transfer(src, dest, size, limit=MAX_PACK):
    check(type(size) is int and 0 < size <= limit)
    while size:
        block = src.read(min(size, 262144))
        check(block, 'incomplete checkout')
        dest.write(block)
        size -= len(block)


def send_source(conn, forge, info, pack):
    # Never buffer private bytes for a later flush on close. Recheck after
    # every wait and partial write, even when the reader keeps making progress.
    deadline = time.monotonic() + (forge.expires - time.time())
    conn.setblocking(False)

    def write(data):
        pending = memoryview(data)
        while pending:
            remaining = min(deadline - time.monotonic(), forge.expires - time.time())
            check(remaining > 0, 'job grant expired')
            forge.live()
            try:
                sent = conn.send(pending)
            except BlockingIOError:
                check(select.select([], [conn], [], min(30, remaining))[1], 'source send timed out')
                continue
            check(sent > 0, 'incomplete checkout')
            pending = pending[sent:]

    pack.seek(0)
    write(json.dumps(info).encode() + b'\n')
    for block in iter(lambda: pack.read(262144), b''):
        write(block)


def handle(conn, forge):
    peer(conn, 10002)
    conn.settimeout(30)
    cid = os.urandom(6).hex()
    with conn.makefile('rwb') as stream, tempfile.TemporaryFile() as pack:
        action = 'unknown'
        try:
            req = receive(stream)
            if isinstance(req, dict) and isinstance(req.get('action'), str):
                action = req['action']
            size = req.get('length', 0)
            check(type(size) is int and 0 <= size <= MAX_PATCH)
            patch = stream.read(size)
            check(len(patch) == size)
            info = forge.dispatch(req, patch, pack)
        except Refused as e:
            payload = {
                'error': str(e),
                'error_code': e.code,
                'retryable': e.retryable,
                'correlation_id': cid,
            }
            payload.update(e.extra)
            print(f'job-git: cid={cid} action={action} code={e.code} retryable={e.retryable}',
                  file=sys.stderr, flush=True)
            send(stream, payload)
            return
        except Exception:
            print(f'job-git: cid={cid} action={action} code=internal_error retryable=True',
                  file=sys.stderr, flush=True)
            send(stream, {
                'error': 'invalid job request or unavailable forge',
                'error_code': 'internal_error',
                'retryable': True,
                'correlation_id': cid,
            })
            return
        if req['action'] in ('source', 'source_pr', 'tooling'):
            return send_source(conn, forge, info, pack)
        send(stream, info)
        if 'size' in info:
            pack.seek(0)
            transfer(pack, stream, info['size'])


def serve():
    check(os.getuid() == 10001)
    os.umask(0o077)
    settings = json.loads(sys.stdin.buffer.read(131072))
    with tempfile.TemporaryDirectory(dir='/tmp') as root, socket.socket(socket.AF_UNIX) as server:
        forge = Forge(Path(root), settings)
        server.bind(SERVER)
        os.chmod(SERVER, 0o660)
        server.listen(4)
        print('ready', flush=True)
        while time.time() < forge.expires:
            server.settimeout(max(1, forge.expires - time.time()))
            try:
                conn, _ = server.accept()
            except TimeoutError:
                return
            with conn:
                try:
                    handle(conn, forge)
                except (Refused, OSError):
                    pass


def _maybe_seed_backend(path, info):
    """Best-effort unprivileged Cargo seed reuse after checkout for voltagecloud/backend."""
    if info.get('repository') != 'voltagecloud/backend':
        return
    if os.environ.get('BUZZ_BACKEND_CACHE_DISABLE') == '1':
        return
    helper = os.environ.get('BUZZ_SEED_CARGO_BIN') or '/usr/local/bin/buzz-seed-cargo'
    if not (os.path.isfile(helper) and os.access(helper, os.X_OK)):
        return
    cmd = [helper, '--backend-safe', '--workspace', str(path), '--repo', 'voltagecloud/backend']
    head = info.get('head')
    if isinstance(head, str) and re.fullmatch(OID, head):
        cmd.extend(['--base-commit', head])
    try:
        subprocess.run(cmd, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                       check=False, timeout=60)
    except (OSError, subprocess.SubprocessError):
        print('buzz-seed-cargo: status=skip reason=seed_helper_error repo=voltagecloud/backend',
              file=sys.stderr, flush=True)


def install(path, info, stream):
    path.mkdir()
    def git(*args, data=b''):
        return execute(['git', *args], os.environ, path, data)
    git('init', '--quiet')
    (path / '.git/shallow').write_text(info['head'] + '\n')
    with tempfile.TemporaryFile() as pack:
        transfer(stream, pack, info['size'])
        pack.seek(0)
        subprocess.run(['git', 'index-pack', '--stdin'], stdin=pack, cwd=path, check=True,
                       stdout=subprocess.DEVNULL, timeout=180)
    git('remote', 'add', 'origin', 'https://github.com/' + info['repository'] + '.git')
    git('update-ref', 'refs/remotes/origin/' + info['source'], info['head'])
    git('checkout', '--quiet', '-b', info['branch'], info['head'])
    _maybe_seed_backend(path, info)


def check_tree(listing):
    check(len(listing) <= MAX_TREE_LISTING and (not listing or listing.endswith(b'\0')),
          'invalid source listing')
    check(listing.count(b'\0') <= MAX_CHECKOUT_ENTRIES, 'too many source entries')
    total = 0
    for record in listing.split(b'\0')[:-1]:
        header, _, name = record.partition(b'\t')
        match = re.fullmatch(rb'(100644 blob|100755 blob|120000 blob|040000 tree|160000 commit) '
                             rb'[0-9a-f]{40} +(-|[0-9]{1,20})', header)
        check(match and name and len(name) < 4096, 'invalid source listing')
        size = match[2]
        if match[1].endswith(b'blob'):
            check(size != b'-', 'invalid source size')
            total += int(size)
            check(total <= MAX_CHECKOUT_BYTES, 'expanded source too large')
        else:
            check(size == b'-', 'invalid source size')


def install_source(path, info, stream):
    """Materialize a verified read-only snapshot. Nothing here can publish."""
    shallow = info.get('shallow')
    check(re.fullmatch(OID, info.get('tree', '')) and info.get('kind') in ('commit', 'pull')
          and isinstance(shallow, list) and 0 < len(shallow) <= MAX_SOURCE_COMMITS + 1
          and len(set(shallow)) == len(shallow)
          and all(isinstance(item, str) and re.fullmatch(OID, item) for item in shallow)
          and (info['kind'] != 'pull' or (re.fullmatch(OID, info.get('merge_base', ''))
                                          and info['merge_base'] in shallow)),
          'invalid source response')
    parent = path.resolve().parent
    check(parent.is_dir(), 'target directory parent is missing')
    inside = subprocess.run(['git', '-C', str(parent), 'rev-parse', '--is-inside-work-tree'],
                            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=os.environ)
    check(inside.returncode != 0, 'do not place a source checkout inside a Git work tree')
    path.mkdir()
    try:
        materialize_source(path, info, stream)
    except BaseException:
        shutil.rmtree(path, ignore_errors=True)
        raise


def materialize_source(path, info, stream):
    env = dict(PATH=os.environ.get('PATH', '/usr/bin:/bin'), LANG='C.UTF-8', HOME=str(path),
               GIT_CONFIG_NOSYSTEM='1', GIT_CONFIG_GLOBAL='/dev/null', GIT_TERMINAL_PROMPT='0')

    def git(*args, output=subprocess.PIPE):
        return execute(['git', '-c', 'core.hooksPath=/dev/null', '-c', 'submodule.recurse=false', *args],
                       env, path, output=output)

    git('init', '--quiet', '--template=')
    git('config', '--local', 'core.hooksPath', '/dev/null')
    (path / '.git/shallow').write_text(''.join(item + '\n' for item in info['shallow']))
    with tempfile.TemporaryFile() as pack:
        transfer(stream, pack, info['size'], MAX_SOURCE_PACK)
        pack.seek(0)
        subprocess.run(['git', 'index-pack', '--stdin', '--strict'], stdin=pack, cwd=path, env=env, check=True,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=180)
    head = info['commit'] if info['kind'] == 'commit' else info['head']
    check(re.fullmatch(OID, head) and git('cat-file', '-t', head).strip() == b'commit'
          and git('rev-parse', head + '^{tree}').decode().strip() == info['tree'], 'source verification failed')
    # Count paths, including directories and repeated object IDs. Bound
    # Git's output file as well as the parser's input.
    with tempfile.TemporaryFile() as listing:
        execute(['git', 'ls-tree', '-rtlz', '--full-tree', head], env, path,
                output=listing, limit=MAX_TREE_LISTING + 1)
        listing.seek(0)
        check_tree(listing.read(MAX_TREE_LISTING + 1))
    if info['kind'] == 'pull':
        base = info['merge_base']
        check(re.fullmatch(OID, base) and base in info['shallow']
              and git('rev-parse', base + '^{tree}').decode().strip() == info['merge_base_tree']
              and git('rev-list', '--count', head, '^' + base).decode().strip() == str(info['commits'])
              and git('rev-list', '--count', head, base).decode().strip() == str(info['commits'] + 1),
              'source verification failed')
        execute(['git', 'merge-base', '--is-ancestor', base, head], env, path)
        git('update-ref', 'refs/source/merge-base', base)
        with tempfile.TemporaryFile() as diff:
            git('diff', '--binary', '--full-index', '--no-ext-diff', '--no-textconv', '--no-renames',
                base, head, output=diff)
            diff.seek(0)
            digest, size = hashlib.sha256(), 0
            for block in iter(lambda: diff.read(262144), b''):
                digest.update(block)
                size += len(block)
        check(digest.hexdigest() == info['diff_sha256'] and size == info['diff_bytes'], 'source verification failed')
    git('update-ref', 'refs/source/head', head)
    # Keep checkout bytes equal to blob bytes even with repository attributes.
    attributes = path / '.git/info/attributes'
    attributes.parent.mkdir(exist_ok=True)
    attributes.write_text('* -text -ident -filter !working-tree-encoding !eol\n')
    git('checkout', '--quiet', '--detach', head)


def install_tooling(path, info, stream, home=None):
    """Write the pinned inputs read-only under $HOME/.local, outside Git and checkpoints."""
    home = Path(home or os.environ.get('HOME') or '/nonexistent').resolve()
    check(home != Path('/') and '..' not in Path(path).parts, 'unsafe tooling directory')
    path = Path(os.path.abspath(path))
    local = home / '.local'
    check(local.is_dir() and not local.is_symlink() and local in path.parents,
          'tooling directory must be under $HOME/.local')
    # Walk from .local without following links so a link cannot redirect the write.
    current = local
    for part in path.relative_to(local).parts[:-1]:
        current = current / part
        check(not current.is_symlink() and current.is_dir(), 'unsafe tooling directory')
    inside = subprocess.run(['git', '-C', str(path.parent), 'rev-parse', '--is-inside-work-tree'],
                            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=os.environ)
    check(inside.returncode != 0, 'do not place tooling inside a Git work tree')
    pinned = {name: (digest, limit) for name, _, digest, limit in TOOLING_FILES}
    metas = info.get('files')
    check(info.get('id') == TOOLING_ID and isinstance(metas, list)
          and [m.get('name') for m in metas] == [name for name, *_ in TOOLING_FILES]
          and all(m.get('sha256') == pinned[m['name']][0] and type(m.get('size')) is int
                  and 0 < m['size'] <= pinned[m['name']][1] for m in metas)
          and info.get('size') == sum(m['size'] for m in metas), 'invalid tooling response')
    check(not os.path.lexists(path), 'tooling directory already exists')
    path.mkdir()
    try:
        for meta in metas:
            fd = os.open(path / meta['name'], os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
            hasher, left = hashlib.sha256(), meta['size']
            with os.fdopen(fd, 'wb') as out:
                while left:
                    block = stream.read(min(left, 262144))
                    check(block, 'incomplete tooling transfer')
                    hasher.update(block)
                    out.write(block)
                    left -= len(block)
            # The pin lives in this client too, so a changed provider cannot widen the inputs.
            check(hasher.hexdigest() == pinned[meta['name']][0], 'tooling checksum mismatch')
            os.chmod(path / meta['name'], 0o444)
        check(stream.read(1) == b'', 'unexpected tooling data')
        for meta in metas:
            check(hashlib.sha256((path / meta['name']).read_bytes()).hexdigest() == pinned[meta['name']][0],
                  'tooling checksum mismatch')
        os.chmod(path, 0o555)
    except BaseException:
        os.chmod(path, 0o755)
        shutil.rmtree(path)
        raise


def route_provider_client():
    # Native provider shells (including agy) cannot see CLIENT. Only the tools
    # UID can connect. Forward argv before opening any files or running Git.
    if os.getuid() != 10001 or not Path(SERVER).parent.is_dir():
        return
    check(Path(SERVER).is_socket(), 'job Git service unavailable')
    shell = '/usr/local/bin/buzz-tools-shell'
    # The bridge falls back to the workspace root for unshared directories.
    # Never publish from a different checkout. Keep all user input out of Bash source.
    script = ('if [[ "$PWD" != "$1" ]]; then echo "run buzz-job-git in the shared workspace" >&2; '
              'exit 1; fi; shift; exec /usr/local/bin/buzz-job-git "$@"')
    os.execve(shell, [shell, '-c', script, 'buzz-job-git', os.getcwd(), *sys.argv[1:]],
              {'BUZZ_TOOLS_SOCKET': '/run/buzz-tools/tools.sock'})


def read_body_file(path):
    """Validate and read a PR body file before contacting the job-git daemon."""
    try:
        info = path.stat()
    except FileNotFoundError:
        raise Refused(f'PR body file not found: {path}', code='missing_body_file') from None
    except PermissionError:
        raise Refused(f'PR body file is not readable: {path}', code='invalid_body_file') from None
    except OSError:
        raise Refused(f'PR body file cannot be accessed: {path}', code='invalid_body_file') from None
    check(stat.S_ISREG(info.st_mode), f'PR body file must be a regular file: {path}',
          code='invalid_body_file')
    check(info.st_size <= MAX_BODY, f'PR body file exceeds {MAX_BODY} bytes',
          code='invalid_body_file')
    try:
        text = path.read_text(encoding='utf-8')
    except (OSError, UnicodeDecodeError):
        raise Refused(f'PR body file is not valid readable UTF-8: {path}',
                      code='invalid_body_file') from None
    check(len(text) <= MAX_BODY, f'PR body file exceeds {MAX_BODY} characters',
          code='invalid_body_file')
    return text


def client():
    parser = argparse.ArgumentParser(description=__doc__)
    actions = parser.add_subparsers(dest='action', required=True)
    for name in ('status', 'checkout', 'publish'):
        cmd = actions.add_parser(name)
        cmd.add_argument('--pr', type=int, help='existing personal Order Up PR number')
        if name == 'checkout':
            cmd.add_argument('directory', type=Path)
        if name == 'publish':
            cmd.add_argument('-m', '--message', required=True)
            body_group = cmd.add_mutually_exclusive_group()
            body_group.add_argument('--body', help='inline PR description (bounded to 60000 characters)')
            body_group.add_argument('--body-file', type=Path, help='readable UTF-8 file containing the PR description')
    cmd = actions.add_parser('source', help='read-only snapshot of an operator-approved source ID')
    cmd.add_argument('id')
    cmd.add_argument('directory', type=Path)
    cmd = actions.add_parser('source-pr', help='pinned read-only snapshot of an existing PR in the assigned repository')
    cmd.add_argument('number', type=int)
    cmd.add_argument('directory', type=Path)
    cmd.add_argument('--expected-sha', help='require this exact 40-character lowercase head commit SHA')
    cmd = actions.add_parser('tooling', help='pinned Terraform Helm inputs, when this run is approved')
    cmd.add_argument('id', choices=[TOOLING_ID])
    cmd.add_argument('directory', type=Path)
    actions.add_parser(
        'propose-workflow',
        help='submit a bounded staged workflow candidate patch for private retention and owner review (no signing/push)',
    )
    args = parser.parse_args()
    req = dict(action=args.action, pr=getattr(args, 'pr', None))
    if args.action in ('source', 'tooling'):
        req = dict(action=args.action, id=args.id)
    elif args.action == 'source-pr':
        req = dict(action='source_pr', number=args.number)
        if args.expected_sha is not None:
            req['expected_sha'] = args.expected_sha
    elif args.action == 'propose-workflow':
        req = dict(action='propose_workflow')
    patch = b''
    if args.action == 'propose-workflow':
        def git(*git_args):
            return execute(['git', *git_args], os.environ, Path.cwd())
        with tempfile.TemporaryFile() as staged:
            execute(['git', 'diff', '--binary', '--cached', '--no-ext-diff', '--no-textconv',
                     '--no-renames', 'HEAD'], os.environ, Path.cwd(), output=staged)
            staged.seek(0)
            patch = staged.read(MAX_PATCH + 1)
        check(0 < len(patch) <= MAX_PATCH, 'stage your changes first (16 MiB maximum patch)',
              code='invalid_request')
        req.update(parent=git('rev-parse', 'HEAD').decode().strip(),
                   tree=git('write-tree').decode().strip(),
                   length=len(patch))
    if args.action == 'publish':
        if args.body_file is not None:
            body_text = read_body_file(args.body_file)
        elif args.body is not None:
            check(len(args.body) <= MAX_BODY and '\0' not in args.body,
                  f'inline PR body exceeds {MAX_BODY} characters or contains NUL',
                  code='invalid_body')
            body_text = args.body
        else:
            body_text = args.message

        def git(*git_args):
            return execute(['git', *git_args], os.environ, Path.cwd())
        with tempfile.TemporaryFile() as staged:
            execute(['git', 'diff', '--binary', '--cached', '--no-ext-diff', '--no-textconv',
                     '--no-renames', 'HEAD'], os.environ, Path.cwd(), output=staged)
            staged.seek(0)
            patch = staged.read(MAX_PATCH + 1)
        check(0 < len(patch) <= MAX_PATCH, 'stage your changes first (16 MiB maximum patch)',
              code='invalid_request')
        req.update(parent=git('rev-parse', 'HEAD').decode().strip(), tree=git('write-tree').decode().strip(),
                   length=len(patch), message=args.message, body=body_text)
    sock_path = Path(CLIENT)
    try:
        sock_stat = sock_path.stat()
    except FileNotFoundError:
        raise Refused('job Git socket missing; verify sandbox tools isolation', code='missing_socket') from None
    except OSError:
        raise Refused('job Git socket inaccessible', code='missing_socket') from None
    check(stat.S_ISSOCK(sock_stat.st_mode), 'job Git socket path is not a UNIX socket',
          code='missing_socket')
    try:
        with socket.socket(socket.AF_UNIX) as conn:
            conn.settimeout(600)
            conn.connect(CLIENT)
            peer(conn, 10001)
            with conn.makefile('rwb') as stream:
                send(stream, req)
                stream.write(patch)
                stream.flush()
                info = receive(stream)
                if 'error' in info:
                    extra = {}
                    for key in ('correlation_id', 'push_confirmed', 'head'):
                        if key in info:
                            extra[key] = info[key]
                    raise Refused(
                        info.get('error') or 'request refused',
                        code=info.get('error_code', 'policy_denied'),
                        retryable=bool(info.get('retryable', False)),
                        extra=extra,
                    )
                if args.action == 'checkout':
                    install(args.directory, info, stream)
                elif args.action in ('source', 'source-pr'):
                    install_source(args.directory, info, stream)
                elif args.action == 'tooling':
                    install_tooling(args.directory, info, stream)
                elif args.action == 'propose-workflow':
                    encoded = json.dumps(info).encode('utf-8')
                    check(len(encoded) <= MAX_WORKER_PROPOSAL_JSON,
                          f'workflow proposal response exceeds {MAX_WORKER_PROPOSAL_JSON} byte limit',
                          code='invalid_proposal')
                    print(encoded.decode('utf-8'))
                    return
                print(json.dumps(info))
    except Refused:
        raise
    except TimeoutError:
        raise Refused('job Git operation timed out', code='timeout', retryable=True) from None
    except (ConnectionRefusedError, BrokenPipeError, ConnectionResetError, FileNotFoundError):
        raise Refused('job Git service connection failed', code='connection_failed', retryable=True) from None


def _format_cli_error(error):
    cid = error.extra.get('correlation_id') or os.urandom(6).hex()
    retryable = 'true' if error.retryable else 'false'
    parts = [f'code={error.code}', f'retryable={retryable}', f'cid={cid}']
    if 'push_confirmed' in error.extra:
        parts.append('push_confirmed=' + ('true' if error.extra['push_confirmed'] else 'false'))
    return f'{error} [{" ".join(parts)}]'


if __name__ == '__main__':
    try:
        if sys.argv[1:] == ['serve']:
            serve()
        else:
            route_provider_client()
            client()
    except Refused as error:
        sys.exit(_format_cli_error(error))
    except Exception:
        cid = os.urandom(6).hex()
        sys.exit(f'job Git operation unavailable [code=internal_error retryable=true cid={cid}]')

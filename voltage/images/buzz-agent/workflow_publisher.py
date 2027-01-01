#!/usr/bin/env python3
"""Two-phase isolated workflow proposal retention, safety review, and trusted publisher.

Phase 1 (worker -> provider):
  The isolated worker submits a bounded patch against a pinned base commit without
  GitHub or AWS credentials. The provider validates the patch against the operator's
  approved workflows + named CI test paths, runs the static workflow safety review,
  retains the exact patch bytes privately for recovery, and returns only metadata
  and a proposal reference. No signing or pushing occurs in Phase 1.

Phase 2 (external trusted publisher):
  After the enrolled owner reviews the proposal metadata and signs a single-use
  v2 kind-24212 authorization (`buzz:workflow-draft:v2`) independent of worker text,
  the trusted publisher outside the worker:
    1. Enforces distinct operator opt-in (default off) and separate scoped GitHub
       authority (never falling back to ordinary worker/job tokens).
    2. Verifies the v2 authorization (scope, repo, branch, expiry, post-proposal
       timing, drift, and durable single-use event ID consumption).
    3. Independently re-verifies the exact retained patch bytes, full base-to-
       candidate tree diff, approved paths, and workflow safety review.
    4. Signs and pushes ONLY to a new managed draft branch (`order-up/...`), opens
       a draft PR (`draft=True`), audits typed failure categories, and safely
       reconciles uncertain push/PR outcomes without exposing bearer material.
"""

from __future__ import annotations

from dataclasses import dataclass
from enum import Enum
import hashlib
import json
import os
from pathlib import Path
import re
import tempfile
import time


VERSION_V2 = 2
PURPOSE_V2 = 'buzz:workflow-draft:v2'
MERGE_MODE = 'human_manual'
MAX_PATCH_BYTES = 16 * 1024 * 1024
MAX_WORKFLOW_BYTES = 256 * 1024
MAX_PROPOSALS = 64
MAX_V2_PATHS = 64
MAX_LIFETIME_SECS = 4 * 3600

OID_RE = re.compile(r'^[0-9a-f]{40}$')
SHA256_RE = re.compile(r'^[0-9a-f]{64}$')
PUBKEY_RE = re.compile(r'^[0-9a-f]{64}$')
RUN_ID_RE = re.compile(r'^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$')
BRANCH_RE = re.compile(r'^order-up/[A-Za-z0-9][A-Za-z0-9_-]{0,150}$')
REPO_RE = re.compile(r'^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$', re.ASCII)
BASE_REF_RE = re.compile(r'^[A-Za-z0-9][A-Za-z0-9._/-]{0,99}$', re.ASCII)
WORKFLOW_PATH_RE = re.compile(
    r'^\.github/workflows/[A-Za-z0-9][A-Za-z0-9._-]{0,127}\.ya?ml$',
    re.ASCII,
)
SAFE_PATH_RE = re.compile(r'^[A-Za-z0-9._/-]{1,256}$', re.ASCII)

# Dangerous permissions that must never be granted or escalated by a workflow draft.
DANGEROUS_PERMISSION_RE = re.compile(
    r'(?im)^\s*(?:permissions\s*:\s*write-all|'
    r'(?:actions|attestations|checks|contents|deployments|id-token|issues|'
    r'models|packages|pages|pull-requests|repository-projects|'
    r'security-events|statuses)\s*:\s*write)\b'
)

# Dangerous triggers or privileged draft execution patterns.
DANGEROUS_TRIGGERS = (
    'pull_request_target',
    'workflow_run',
    'issue_comment',
    'discussion',
    'discussion_comment',
)

# Untrusted GitHub event expressions that enable script injection in `run:` steps.
UNTRUSTED_EXPRESSION_RE = re.compile(
    r'\$\{\{\s*github\.(?:'
    r'event\.pull_request\.(?:title|body|head\.ref|head\.label)|'
    r'event\.issue\.(?:title|body)|'
    r'event\.comment\.body|'
    r'event\.review\.body|'
    r'event\.commits\[[^\]]*\]\.message|'
    r'event\.head_commit\.message|'
    r'head_ref'
    r')\b'
)

# OIDC / cloud credential actions that must not be added or modified.
OIDC_ACTION_RE = re.compile(
    r'(?i)(?:aws-actions/configure-aws-credentials|google-github-actions/auth|'
    r'azure/login|role-to-assume\s*:)'
)

USES_LINE_RE = re.compile(r'^\s*(?:-\s*)?uses\s*:\s*[\'"]?([^\s\'"]+)', re.ASCII)
RUNS_ON_LINE_RE = re.compile(r'^\s*runs-on\s*:\s*(.+)$', re.ASCII)
ENVIRONMENT_LINE_RE = re.compile(r'^\s*environment\s*:\s*(.*)$', re.ASCII)
SECRETS_INHERIT_RE = re.compile(r'(?im)^\s*secrets\s*:\s*inherit\b')
CHECKOUT_HEAD_REF_RE = re.compile(
    r'(?i)^\s*ref\s*:\s*[\'"]?\$\{\{\s*github\.event\.pull_request\.head\.'
)


class FailureCategory(str, Enum):
    """Typed failure categories recorded in audit logs and refusal responses."""

    MISSING_AUTHORIZATION = 'missing_authorization'
    EXPIRED_AUTHORIZATION = 'expired_authorization'
    REPLAYED_AUTHORIZATION = 'replayed_authorization'
    CHANGED_AUTHORIZATION = 'changed_authorization'
    SCOPE_MISMATCH = 'scope_mismatch'
    BRANCH_MISMATCH = 'branch_mismatch'
    REPOSITORY_MISMATCH = 'repository_mismatch'
    UNAPPROVED_PATH = 'unapproved_path'
    MIXED_PATHS = 'mixed_paths'
    UNSAFE_DIFF = 'unsafe_diff'
    PRIVILEGE_ESCALATION = 'privilege_escalation'
    MISSING_PUBLISHER_AUTHORITY = 'missing_publisher_authority'
    OPERATOR_OPT_IN_REQUIRED = 'operator_opt_in_required'
    PATCH_MISMATCH = 'patch_mismatch'
    TREE_MISMATCH = 'tree_mismatch'
    BASE_DRIFT = 'base_drift'
    UNCERTAIN_PUBLICATION = 'uncertain_publication'
    SIGNING_UNAVAILABLE = 'signing_unavailable'
    GITHUB_ERROR = 'github_error'
    INVALID_PROPOSAL = 'invalid_proposal'


class PublisherRefusal(Exception):
    """Fail-closed typed refusal that never exposes bearer material."""

    def __init__(
        self,
        category: FailureCategory,
        message: str,
        *,
        retryable: bool = False,
        extra: dict | None = None,
    ):
        super().__init__(message)
        self.category = category
        self.retryable = retryable
        self.extra = dict(extra or {})


def sanitize_text(text: str, secrets: tuple[str, ...] = ()) -> str:
    """Redact any secret/bearer material before logging or returning diagnostics."""
    out = str(text)
    for secret in secrets:
        if secret and len(secret) >= 6:
            out = out.replace(secret, '[REDACTED]')
    out = re.sub(r'(?i)(bearer\s+)[A-Za-z0-9._~+/=-]+', r'\1[REDACTED]', out)
    out = re.sub(r'\b(?:ghp|gho|ghu|ghs|ghr|github_pat)_[A-Za-z0-9_]+\b', '[REDACTED]', out)
    return out


def _atomic_write_bytes(path: Path, data: bytes, *, mode: int = 0o600) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix='.tmp-', dir=str(path.parent))
    tmp_path = Path(tmp_name)
    try:
        os.fchmod(fd, mode)
        with os.fdopen(fd, 'wb') as fh:
            fh.write(data)
            fh.flush()
            os.fsync(fh.fileno())
        os.replace(tmp_path, path)
    except Exception:
        try:
            tmp_path.unlink(missing_ok=True)
        except OSError:
            pass
        raise


def is_valid_v2_repo_path(path: str) -> bool:
    """Validate an exact ASCII repo-relative path for v2 workflow proposals."""
    if not (isinstance(path, str) and SAFE_PATH_RE.fullmatch(path)):
        return False
    if path.startswith('/') or path.endswith('/') or '//' in path or '\\' in path:
        return False
    parts = path.split('/')
    if any(part in ('', '.', '..') for part in parts):
        return False
    first = parts[0].lower()
    if first in ('.git', '.gitmodules'):
        return False
    if first == '.github':
        return WORKFLOW_PATH_RE.fullmatch(path) is not None and '..' not in path
    return True


def validate_v2_paths(paths: list[str]) -> list[str]:
    """Validate sorted, unique, case-collision-free exact ASCII repo-relative paths."""
    if not isinstance(paths, list) or not (1 <= len(paths) <= MAX_V2_PATHS):
        raise PublisherRefusal(FailureCategory.SCOPE_MISMATCH, 'paths must be a non-empty bounded list')
    lower_seen: set[str] = set()
    for idx, path in enumerate(paths):
        if not is_valid_v2_repo_path(path):
            raise PublisherRefusal(FailureCategory.UNAPPROVED_PATH, f'invalid path: {path!r}')
        if idx > 0 and paths[idx - 1] >= path:
            raise PublisherRefusal(
                FailureCategory.SCOPE_MISMATCH,
                'paths must be strictly sorted and unique',
            )
        low = path.lower()
        if low in lower_seen:
            raise PublisherRefusal(FailureCategory.UNSAFE_DIFF, 'case-colliding paths in proposal')
        lower_seen.add(low)
    return list(paths)


def parse_operator_opt_in(raw: dict | None) -> dict:
    """Validate distinct operator opt-in for two-phase workflow proposals / publisher.

    Default is OFF (None or enabled=False fails closed).
    """
    if raw is None:
        raise PublisherRefusal(
            FailureCategory.OPERATOR_OPT_IN_REQUIRED,
            'workflow proposal/publisher operator opt-in is disabled by default',
        )
    if not isinstance(raw, dict) or type(raw.get('enabled')) is not bool:
        raise PublisherRefusal(
            FailureCategory.OPERATOR_OPT_IN_REQUIRED,
            'invalid workflow operator opt-in configuration',
        )
    if not raw['enabled']:
        raise PublisherRefusal(
            FailureCategory.OPERATOR_OPT_IN_REQUIRED,
            'workflow proposal/publisher operator opt-in is disabled',
        )
    allowed_keys = {'enabled', 'approved_workflows', 'approved_ci_tests', 'proposal_dir'}
    if not (set(raw) <= allowed_keys):
        raise PublisherRefusal(
            FailureCategory.OPERATOR_OPT_IN_REQUIRED,
            'unknown keys in workflow operator opt-in',
        )
    raw_wf = raw.get('approved_workflows', [])
    raw_ci = raw.get('approved_ci_tests', [])
    if not isinstance(raw_wf, list) or not isinstance(raw_ci, list):
        raise PublisherRefusal(
            FailureCategory.OPERATOR_OPT_IN_REQUIRED,
            'approved_workflows and approved_ci_tests must be lists',
        )
    approved_wf: set[str] = set()
    for p in raw_wf:
        if not (isinstance(p, str) and WORKFLOW_PATH_RE.fullmatch(p) and '..' not in p):
            raise PublisherRefusal(
                FailureCategory.OPERATOR_OPT_IN_REQUIRED,
                'invalid approved_workflows entry',
            )
        approved_wf.add(p)
    approved_ci: set[str] = set()
    for p in raw_ci:
        if not (is_valid_v2_repo_path(p) and not p.lower().startswith('.github/')):
            raise PublisherRefusal(
                FailureCategory.OPERATOR_OPT_IN_REQUIRED,
                'invalid approved_ci_tests entry',
            )
        approved_ci.add(p)
    if not (approved_wf or approved_ci):
        raise PublisherRefusal(
            FailureCategory.OPERATOR_OPT_IN_REQUIRED,
            'operator opt-in must name at least one approved workflow or CI test path',
        )
    return {
        'enabled': True,
        'approved_workflows': frozenset(approved_wf),
        'approved_ci_tests': frozenset(approved_ci),
    }


def _extract_triggers(yaml_text: str) -> set[str]:
    """Extract workflow trigger names under `on:` from a GitHub Actions YAML file."""
    triggers: set[str] = set()
    lines = yaml_text.splitlines()
    in_on = False
    on_indent = -1
    for line in lines:
        stripped = line.strip()
        if not stripped or stripped.startswith('#'):
            continue
        indent = len(line) - len(line.lstrip(' '))
        if not in_on:
            m = re.match(r'^on\s*:\s*(.*)$', line)
            if m:
                rest = m.group(1).strip()
                if rest:
                    if rest.startswith('[') and rest.endswith(']'):
                        for item in rest[1:-1].split(','):
                            name = item.strip().strip('\'"')
                            if name:
                                triggers.add(name)
                    else:
                        triggers.add(rest.strip('\'"'))
                else:
                    in_on = True
                    on_indent = indent
        else:
            if indent <= on_indent:
                in_on = False
                continue
            if stripped.startswith('- '):
                triggers.add(stripped[2:].strip().strip('\'"'))
            elif ':' in stripped:
                key = stripped.split(':', 1)[0].strip().strip('\'"')
                if indent <= on_indent + 2 and key:
                    triggers.add(key)
    return triggers


def _extract_runs_on(yaml_text: str) -> set[str]:
    runners: set[str] = set()
    for line in yaml_text.splitlines():
        m = RUNS_ON_LINE_RE.match(line)
        if m:
            val = m.group(1).split('#', 1)[0].strip()
            if val:
                runners.add(val)
    return runners


def _extract_environments(yaml_text: str) -> list[str]:
    envs: list[str] = []
    for line in yaml_text.splitlines():
        m = ENVIRONMENT_LINE_RE.match(line)
        if m:
            envs.append(line.strip())
    return envs


def _extract_uses(yaml_text: str) -> list[str]:
    uses: list[str] = []
    for line in yaml_text.splitlines():
        m = USES_LINE_RE.match(line)
        if m:
            uses.append(m.group(1).split('#', 1)[0].strip())
    return uses


def _is_pinned_external_uses(ref: str) -> bool:
    if ref.startswith('./'):
        return True
    if ref.startswith('docker://'):
        return bool(re.search(r'@sha256:[0-9a-f]{64}$', ref))
    if '@' not in ref:
        return False
    _, pin = ref.rsplit('@', 1)
    return OID_RE.fullmatch(pin) is not None


def review_workflow_yaml(path: str, base_text: str, candidate_text: str) -> dict:
    """Trusted static safety review of a modified GitHub Actions workflow file.

    Reviews permissions, triggers, runner, external actions, reusable workflows,
    OIDC, environments, and PR/push safety before any signing or push.
    Fails closed with FailureCategory.PRIVILEGE_ESCALATION on any violation.
    """
    findings: list[str] = []

    # 1. Permissions: forbid write-all or any write scope escalation.
    base_perms = set(DANGEROUS_PERMISSION_RE.findall(base_text))
    cand_perms = set(DANGEROUS_PERMISSION_RE.findall(candidate_text))
    if cand_perms or (
        re.search(r'(?m)^\s*permissions\s*:\s*\{\s*\}', base_text)
        and not re.search(r'(?m)^\s*permissions\s*:\s*\{\s*\}', candidate_text)
    ):
        findings.append(f'{path}: write permissions or permission relaxation detected')
    elif cand_perms - base_perms:
        findings.append(f'{path}: permission escalation detected')

    # 2. Triggers: forbid dangerous triggers and unapproved trigger additions.
    base_triggers = _extract_triggers(base_text)
    cand_triggers = _extract_triggers(candidate_text)
    for bad in DANGEROUS_TRIGGERS:
        if bad in cand_triggers:
            findings.append(f'{path}: forbidden privileged trigger {bad}')
    added_triggers = cand_triggers - base_triggers
    if added_triggers:
        findings.append(f'{path}: unapproved trigger addition {sorted(added_triggers)}')

    # 3. Runner: forbid self-hosted and unapproved runner changes.
    base_runners = _extract_runs_on(base_text)
    cand_runners = _extract_runs_on(candidate_text)
    for r in cand_runners:
        if 'self-hosted' in r.lower():
            findings.append(f'{path}: self-hosted runner is forbidden')
    if cand_runners - base_runners:
        findings.append(f'{path}: unapproved runner change {sorted(cand_runners - base_runners)}')

    # 4 & 5. External actions and reusable workflows: require full SHA pin, forbid secrets: inherit.
    for uses_ref in _extract_uses(candidate_text):
        if not _is_pinned_external_uses(uses_ref):
            findings.append(f'{path}: unpinned external action or reusable workflow {uses_ref}')
    if SECRETS_INHERIT_RE.search(candidate_text):
        findings.append(f'{path}: reusable workflow secrets: inherit is forbidden')

    # 6. OIDC: forbid adding or modifying OIDC/cloud credential actions or id-token.
    base_oidc = set(OIDC_ACTION_RE.findall(base_text))
    cand_oidc = set(OIDC_ACTION_RE.findall(candidate_text))
    if cand_oidc - base_oidc or (
        re.search(r'(?i)id-token\s*:\s*write', candidate_text)
    ):
        findings.append(f'{path}: OIDC or cloud credential configuration is forbidden')

    # 7. Environments: forbid adding or changing deployment environments.
    if _extract_environments(candidate_text) != _extract_environments(base_text):
        findings.append(f'{path}: environment configuration changed')

    # 8. PR/push safety: forbid script injection expressions and unsafe checkout ref.
    if UNTRUSTED_EXPRESSION_RE.search(candidate_text):
        findings.append(f'{path}: untrusted PR/issue expression interpolation detected')
    for line in candidate_text.splitlines():
        if CHECKOUT_HEAD_REF_RE.match(line):
            findings.append(f'{path}: unsafe pull_request head checkout ref detected')

    if findings:
        raise PublisherRefusal(
            FailureCategory.PRIVILEGE_ESCALATION,
            '; '.join(findings),
            extra={'findings': findings},
        )

    return {
        'path': path,
        'passed': True,
        'checked_dimensions': [
            'permissions',
            'triggers',
            'runner',
            'external_actions',
            'reusable_workflows',
            'oidc',
            'environments',
            'pr_push_safety',
        ],
    }


def verify_candidate_diff(
    git_fn,
    *,
    base_oid: str,
    candidate_tree: str,
    approved_workflows: frozenset[str],
    approved_ci_tests: frozenset[str],
    expected_paths: list[str] | None = None,
) -> tuple[list[str], list[dict]]:
    """Independently verify the entire base-to-candidate tree diff and run workflow review.

    Fails closed on:
      - empty diff
      - renames, copies, deletions, mode changes, symlinks, submodules, special files
      - case-insensitive path collisions in .github / .github/workflows / changed paths
      - unapproved paths or mixed approved + unapproved paths
      - any workflow safety violation
    """
    raw = git_fn('diff-tree', '--no-renames', '--raw', '-r', '-z', base_oid, candidate_tree)
    tokens = raw.split(b'\0')
    if not tokens or (len(tokens) == 1 and tokens[0] == b''):
        raise PublisherRefusal(FailureCategory.INVALID_PROPOSAL, 'candidate diff is empty')
    if tokens[-1] == b'':
        tokens = tokens[:-1]
    if len(tokens) % 2 != 0:
        raise PublisherRefusal(FailureCategory.UNSAFE_DIFF, 'malformed git diff-tree output')

    all_approved = approved_workflows | approved_ci_tests
    changed_paths: list[str] = []
    entries: list[tuple[str, str, str, str, str, str]] = []
    approved_seen: list[str] = []
    unapproved_seen: list[str] = []

    for i in range(0, len(tokens), 2):
        meta = tokens[i]
        raw_path = tokens[i + 1]
        m = re.fullmatch(
            rb':([0-7]{6}) ([0-7]{6}) ([0-9a-f]{40}) ([0-9a-f]{40}) ([A-Z][0-9]*)',
            meta,
        )
        if m is None:
            raise PublisherRefusal(FailureCategory.UNSAFE_DIFF, 'unsupported git diff entry')
        old_mode = m.group(1).decode('ascii')
        new_mode = m.group(2).decode('ascii')
        old_oid = m.group(3).decode('ascii')
        new_oid = m.group(4).decode('ascii')
        status = m.group(5).decode('ascii')
        try:
            path = raw_path.decode('ascii')
        except UnicodeDecodeError:
            raise PublisherRefusal(
                FailureCategory.UNAPPROVED_PATH,
                'non-ASCII path is not permitted',
            ) from None

        if status not in ('A', 'M'):
            raise PublisherRefusal(
                FailureCategory.UNSAFE_DIFF,
                f'forbidden change type {status} for {path}',
            )
        if new_mode != '100644' or (status == 'M' and old_mode != '100644') or (
            status == 'A' and old_mode != '000000'
        ):
            raise PublisherRefusal(
                FailureCategory.UNSAFE_DIFF,
                f'forbidden file mode or special file ({old_mode}->{new_mode}) for {path}',
            )
        if not is_valid_v2_repo_path(path):
            unapproved_seen.append(path)
        elif path in all_approved:
            approved_seen.append(path)
        else:
            unapproved_seen.append(path)
        changed_paths.append(path)
        entries.append((path, old_mode, new_mode, old_oid, new_oid, status))

    if unapproved_seen:
        if approved_seen:
            raise PublisherRefusal(
                FailureCategory.MIXED_PATHS,
                f'mixed approved and unapproved paths: {sorted(unapproved_seen)}',
            )
        raise PublisherRefusal(
            FailureCategory.UNAPPROVED_PATH,
            f'unapproved paths: {sorted(unapproved_seen)}',
        )

    sorted_paths = validate_v2_paths(sorted(changed_paths))
    if expected_paths is not None and sorted_paths != expected_paths:
        raise PublisherRefusal(
            FailureCategory.CHANGED_AUTHORIZATION,
            'candidate diff paths do not match authorized paths',
        )

    # Check case collisions in .github and .github/workflows.
    top = git_fn('ls-tree', '-z', '--name-only', candidate_tree)
    for name in top.split(b'\0'):
        if name and name.lower() == b'.github' and name != b'.github':
            raise PublisherRefusal(FailureCategory.UNSAFE_DIFF, 'ambiguous .github directory case')
    if any(p.startswith('.github/workflows/') for p in sorted_paths):
        gh_entries = git_fn('ls-tree', '-z', '--name-only', candidate_tree, '--', '.github/')
        for name in gh_entries.split(b'\0'):
            if name and name.lower() == b'.github/workflows' and name != b'.github/workflows':
                raise PublisherRefusal(
                    FailureCategory.UNSAFE_DIFF,
                    'ambiguous .github/workflows directory case',
                )
        wf_entries = git_fn('ls-tree', '-z', '--name-only', candidate_tree, '--', '.github/workflows/')
        wf_lower_map: dict[bytes, bytes] = {}
        for name in wf_entries.split(b'\0'):
            if not name:
                continue
            low = name.lower()
            if low in wf_lower_map and wf_lower_map[low] != name:
                raise PublisherRefusal(
                    FailureCategory.UNSAFE_DIFF,
                    'case-colliding workflow entry in .github/workflows/',
                )
            wf_lower_map[low] = name

    reviews: list[dict] = []
    for path, _old_mode, _new_mode, old_oid, new_oid, status in entries:
        if path in approved_workflows:
            # Support approved *existing* workflows only (no unapproved new workflow creation).
            if status != 'M':
                raise PublisherRefusal(
                    FailureCategory.UNAPPROVED_PATH,
                    f'approved workflow {path} must already exist in base (status={status})',
                )
            size_text = git_fn('cat-file', '-s', new_oid).decode('ascii').strip()
            if not (size_text.isdecimal() and 0 < int(size_text) <= MAX_WORKFLOW_BYTES):
                raise PublisherRefusal(
                    FailureCategory.INVALID_PROPOSAL,
                    f'workflow {path} is empty or exceeds size limit',
                )
            base_blob = git_fn('cat-file', 'blob', old_oid).decode('utf-8')
            cand_blob = git_fn('cat-file', 'blob', new_oid).decode('utf-8')
            reviews.append(review_workflow_yaml(path, base_blob, cand_blob))

    return sorted_paths, reviews


class ProposalStore:
    """Private provider-only storage for retained workflow candidate patches."""

    def __init__(self, root: Path):
        self.root = Path(root)
        self.root.mkdir(parents=True, exist_ok=True)
        os.chmod(self.root, 0o700)

    def _proposal_paths(self, proposal_id: str) -> tuple[Path, Path]:
        if not SHA256_RE.fullmatch(proposal_id):
            raise PublisherRefusal(FailureCategory.INVALID_PROPOSAL, 'invalid proposal_id')
        return self.root / f'{proposal_id}.json', self.root / f'{proposal_id}.patch'

    def retain(
        self,
        *,
        repository: str,
        base_ref: str,
        base: str,
        branch: str,
        run: str,
        paths: list[str],
        candidate_tree: str,
        patch_bytes: bytes,
        reviews: list[dict],
        now: int | None = None,
    ) -> dict:
        if not (0 < len(patch_bytes) <= MAX_PATCH_BYTES):
            raise PublisherRefusal(FailureCategory.INVALID_PROPOSAL, 'patch empty or too large')
        existing = list(self.root.glob('*.json'))
        patch_sha256 = hashlib.sha256(patch_bytes).hexdigest()
        proposal_id = hashlib.sha256(
            f'{repository}\0{base}\0{candidate_tree}\0{patch_sha256}'.encode('ascii')
        ).hexdigest()
        meta_path, patch_path = self._proposal_paths(proposal_id)
        if not meta_path.exists() and len(existing) >= MAX_PROPOSALS:
            raise PublisherRefusal(
                FailureCategory.INVALID_PROPOSAL,
                'retained workflow proposal store is full',
            )
        created_at = int(time.time()) if now is None else int(now)
        record = {
            'status': 'proposed',
            'proposal_id': proposal_id,
            'repository': repository,
            'base_ref': base_ref,
            'base': base,
            'branch': branch,
            'run': run,
            'paths': list(paths),
            'candidate_tree': candidate_tree,
            'patch_sha256': patch_sha256,
            'patch_bytes': len(patch_bytes),
            'draft_only': True,
            'created_at': created_at,
            'reviews': reviews,
        }
        _atomic_write_bytes(patch_path, patch_bytes, mode=0o600)
        _atomic_write_bytes(meta_path, json.dumps(record, sort_keys=True).encode('utf-8'), mode=0o600)
        return self.public_metadata(record)

    @staticmethod
    def public_metadata(record: dict) -> dict:
        """Return ONLY review metadata/reference (never raw patch or secret material)."""
        return {
            'status': 'proposed',
            'proposal_id': record['proposal_id'],
            'repository': record['repository'],
            'base_ref': record['base_ref'],
            'base': record['base'],
            'branch': record['branch'],
            'run': record['run'],
            'paths': list(record['paths']),
            'candidate_tree': record['candidate_tree'],
            'patch_sha256': record['patch_sha256'],
            'patch_bytes': record['patch_bytes'],
            'draft_only': True,
            'created_at': record['created_at'],
            'reviews': list(record.get('reviews', [])),
        }

    def load(self, proposal_id: str) -> tuple[dict, bytes]:
        meta_path, patch_path = self._proposal_paths(proposal_id)
        if not meta_path.is_file() or not patch_path.is_file():
            raise PublisherRefusal(FailureCategory.INVALID_PROPOSAL, 'retained proposal not found')
        meta = json.loads(meta_path.read_text(encoding='utf-8'))
        patch_bytes = patch_path.read_bytes()
        actual_sha = hashlib.sha256(patch_bytes).hexdigest()
        if actual_sha != meta.get('patch_sha256'):
            raise PublisherRefusal(
                FailureCategory.PATCH_MISMATCH,
                'retained patch digest does not match proposal metadata',
            )
        return meta, patch_bytes


class ReplayStore:
    """Durable single-use consumption store for signed workflow authorization event IDs."""

    def __init__(self, root: Path):
        self.root = Path(root)
        self.root.mkdir(parents=True, exist_ok=True)
        os.chmod(self.root, 0o700)

    def consume_once(self, event_id: str, expires: int) -> None:
        if not SHA256_RE.fullmatch(event_id):
            raise PublisherRefusal(FailureCategory.SCOPE_MISMATCH, 'invalid signed event_id')
        marker = self.root / f'{event_id}.used'
        payload = json.dumps({'event_id': event_id, 'expires': expires}).encode('utf-8')
        try:
            fd = os.open(marker, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
        except FileExistsError:
            raise PublisherRefusal(
                FailureCategory.REPLAYED_AUTHORIZATION,
                'workflow draft authorization event_id has already been consumed',
            ) from None
        try:
            with os.fdopen(fd, 'wb') as fh:
                fh.write(payload)
                fh.flush()
                os.fsync(fh.fileno())
        except Exception:
            marker.unlink(missing_ok=True)
            raise


class AuditLog:
    """Append-only sanitized JSONL audit log for typed publication outcomes."""

    def __init__(self, path: Path, secrets: tuple[str, ...] = ()):
        self.path = Path(path)
        self.path.parent.mkdir(parents=True, exist_ok=True)
        self._secrets = secrets

    def record(
        self,
        *,
        outcome: str,
        category: FailureCategory | None = None,
        proposal_id: str | None = None,
        event_id: str | None = None,
        repository: str | None = None,
        branch: str | None = None,
        detail: str = '',
        now: int | None = None,
    ) -> dict:
        entry = {
            'timestamp': int(time.time()) if now is None else int(now),
            'outcome': outcome,
            'failure_category': category.value if category is not None else None,
            'proposal_id': proposal_id,
            'event_id': event_id,
            'repository': repository,
            'branch': branch,
            'detail': sanitize_text(detail, self._secrets),
        }
        line = (json.dumps(entry, sort_keys=True) + '\n').encode('utf-8')
        fd = os.open(self.path, os.O_CREAT | os.O_APPEND | os.O_WRONLY, 0o600)
        with os.fdopen(fd, 'ab') as fh:
            fh.write(line)
            fh.flush()
            os.fsync(fh.fileno())
        return entry

    def read_all(self) -> list[dict]:
        if not self.path.is_file():
            return []
        return [
            json.loads(line)
            for line in self.path.read_text(encoding='utf-8').splitlines()
            if line.strip()
        ]


class PublicationJournal:
    """Durable state machine for safely reconciling uncertain push/PR publication."""

    def __init__(self, root: Path):
        self.root = Path(root)
        self.root.mkdir(parents=True, exist_ok=True)
        os.chmod(self.root, 0o700)

    def _path(self, key: str) -> Path:
        if not SHA256_RE.fullmatch(key):
            raise PublisherRefusal(FailureCategory.INVALID_PROPOSAL, 'invalid journal key')
        return self.root / f'{key}.json'

    def write(self, key: str, state: dict) -> None:
        _atomic_write_bytes(self._path(key), json.dumps(state, sort_keys=True).encode('utf-8'))

    def read(self, key: str) -> dict | None:
        p = self._path(key)
        if not p.is_file():
            return None
        return json.loads(p.read_text(encoding='utf-8'))


@dataclass(frozen=True)
class PublisherAuthority:
    """Separate scoped GitHub authority for the external trusted publisher.

    Strictly forbids falling back to ordinary worker/job tokens.
    """

    token: str
    ordinary_tokens: tuple[str, ...] = ()

    def validate(self) -> str:
        tok = (self.token or '').strip()
        if not tok:
            raise PublisherRefusal(
                FailureCategory.MISSING_PUBLISHER_AUTHORITY,
                'trusted workflow publisher requires its own scoped GitHub token',
            )
        for ordinary in self.ordinary_tokens:
            if ordinary and tok == ordinary.strip():
                raise PublisherRefusal(
                    FailureCategory.MISSING_PUBLISHER_AUTHORITY,
                    'trusted workflow publisher must not fall back to ordinary worker tokens',
                )
        return tok


def validate_v2_authorization(
    auth: dict | None,
    *,
    expected_owner: str,
    expected_repository: str,
    expected_base_ref: str,
    expected_branch: str,
    expected_run: str,
    proposal_meta: dict,
    now: int,
) -> dict:
    """Validate an owner-signed v2 authorization against proposal metadata and scope."""
    if auth is None:
        raise PublisherRefusal(
            FailureCategory.MISSING_AUTHORIZATION,
            'owner-signed v2 workflow draft authorization is required',
        )
    if not isinstance(auth, dict):
        raise PublisherRefusal(FailureCategory.SCOPE_MISMATCH, 'invalid authorization object')

    required = {
        'version',
        'purpose',
        'repository',
        'base_ref',
        'base',
        'paths',
        'candidate_tree',
        'patch_sha256',
        'draft_only',
        'run',
        'branch',
        'owner',
        'expires',
        'merge_mode',
        'event_id',
        'created_at',
    }
    if set(auth) != required:
        raise PublisherRefusal(
            FailureCategory.SCOPE_MISMATCH,
            'authorization contains unknown or missing fields',
        )
    if auth['version'] != VERSION_V2 or auth['purpose'] != PURPOSE_V2:
        raise PublisherRefusal(FailureCategory.SCOPE_MISMATCH, 'unsupported authorization version/purpose')
    if auth['draft_only'] is not True or auth['merge_mode'] != MERGE_MODE:
        raise PublisherRefusal(FailureCategory.SCOPE_MISMATCH, 'authorization must require draft_only=true and human_manual')
    if not (isinstance(auth['event_id'], str) and SHA256_RE.fullmatch(auth['event_id'])):
        raise PublisherRefusal(FailureCategory.SCOPE_MISMATCH, 'invalid signed event_id')
    if not (isinstance(auth['owner'], str) and PUBKEY_RE.fullmatch(auth['owner']) and auth['owner'] == expected_owner):
        raise PublisherRefusal(FailureCategory.SCOPE_MISMATCH, 'authorization owner mismatch')
    if not (isinstance(auth['repository'], str) and REPO_RE.fullmatch(auth['repository'])):
        raise PublisherRefusal(FailureCategory.REPOSITORY_MISMATCH, 'invalid repository')
    if auth['repository'] != expected_repository or auth['repository'] != proposal_meta['repository']:
        raise PublisherRefusal(FailureCategory.REPOSITORY_MISMATCH, 'authorization repository mismatch')
    if not (isinstance(auth['base_ref'], str) and BASE_REF_RE.fullmatch(auth['base_ref'])):
        raise PublisherRefusal(FailureCategory.SCOPE_MISMATCH, 'invalid base_ref')
    if auth['base_ref'] != expected_base_ref or auth['base_ref'] != proposal_meta['base_ref']:
        raise PublisherRefusal(FailureCategory.SCOPE_MISMATCH, 'authorization base_ref mismatch')
    if not (isinstance(auth['run'], str) and RUN_ID_RE.fullmatch(auth['run']) and auth['run'] == expected_run):
        raise PublisherRefusal(FailureCategory.SCOPE_MISMATCH, 'authorization run mismatch')
    derived_branch = f"order-up/pa-{expected_run[:8]}-{expected_run[:8]}"
    if not (
        isinstance(auth['branch'], str)
        and BRANCH_RE.fullmatch(auth['branch'])
        and auth['branch'] == expected_branch
        and auth['branch'] == derived_branch
        and auth['branch'] == proposal_meta['branch']
    ):
        raise PublisherRefusal(FailureCategory.BRANCH_MISMATCH, 'authorization branch mismatch')
    if type(auth['expires']) is not int or type(auth['created_at']) is not int:
        raise PublisherRefusal(FailureCategory.SCOPE_MISMATCH, 'invalid authorization timestamps')
    if auth['expires'] <= now or auth['created_at'] >= auth['expires']:
        raise PublisherRefusal(FailureCategory.EXPIRED_AUTHORIZATION, 'workflow draft authorization expired')
    if auth['expires'] - now > MAX_LIFETIME_SECS:
        raise PublisherRefusal(FailureCategory.EXPIRED_AUTHORIZATION, 'workflow draft expiry exceeds maximum lifetime')
    if auth['created_at'] < proposal_meta['created_at']:
        raise PublisherRefusal(
            FailureCategory.SCOPE_MISMATCH,
            'owner approval must be signed after the proposal was retained',
        )

    auth_paths = validate_v2_paths(auth['paths'])
    if not (isinstance(auth['base'], str) and OID_RE.fullmatch(auth['base'])):
        raise PublisherRefusal(FailureCategory.BASE_DRIFT, 'invalid base OID')
    if auth['base'] != proposal_meta['base']:
        raise PublisherRefusal(FailureCategory.CHANGED_AUTHORIZATION, 'authorization base does not match proposal')
    if not (isinstance(auth['candidate_tree'], str) and OID_RE.fullmatch(auth['candidate_tree'])):
        raise PublisherRefusal(FailureCategory.TREE_MISMATCH, 'invalid candidate_tree OID')
    if auth['candidate_tree'] != proposal_meta['candidate_tree']:
        raise PublisherRefusal(
            FailureCategory.CHANGED_AUTHORIZATION,
            'authorization candidate_tree does not match proposal',
        )
    if not (isinstance(auth['patch_sha256'], str) and SHA256_RE.fullmatch(auth['patch_sha256'])):
        raise PublisherRefusal(FailureCategory.PATCH_MISMATCH, 'invalid patch_sha256')
    if auth['patch_sha256'] != proposal_meta['patch_sha256']:
        raise PublisherRefusal(
            FailureCategory.CHANGED_AUTHORIZATION,
            'authorization patch_sha256 does not match proposal',
        )
    if auth_paths != proposal_meta['paths']:
        raise PublisherRefusal(
            FailureCategory.CHANGED_AUTHORIZATION,
            'authorization paths do not match proposal',
        )
    return auth


class TrustedWorkflowPublisher:
    """External trusted publisher for Phase 2 workflow draft publication.

    Runs outside the worker with distinct operator opt-in and separate scoped
    GitHub authority. Never falls back to ordinary worker tokens.
    """

    def __init__(
        self,
        *,
        operator_opt_in: dict | None,
        authority: PublisherAuthority,
        proposals: ProposalStore,
        replays: ReplayStore,
        journal: PublicationJournal,
        audit: AuditLog,
        git_fn,
        sign_commit_fn,
        remote_branch_oid_fn,
        push_branch_fn,
        find_draft_pr_fn,
        create_draft_pr_fn,
        confirm_draft_pr_fn,
    ):
        self.operator_opt_in_raw = operator_opt_in
        self.authority = authority
        self.proposals = proposals
        self.replays = replays
        self.journal = journal
        self.audit = audit
        self.git_fn = git_fn
        self.sign_commit_fn = sign_commit_fn
        self.remote_branch_oid_fn = remote_branch_oid_fn
        self.push_branch_fn = push_branch_fn
        self.find_draft_pr_fn = find_draft_pr_fn
        self.create_draft_pr_fn = create_draft_pr_fn
        self.confirm_draft_pr_fn = confirm_draft_pr_fn

    def publish(
        self,
        *,
        proposal_id: str,
        authorization: dict | None,
        expected_owner: str,
        expected_repository: str,
        expected_base_ref: str,
        expected_branch: str,
        expected_run: str,
        commit_message: str,
        pr_body: str,
        now: int | None = None,
    ) -> dict:
        ts = int(time.time()) if now is None else int(now)
        event_id = authorization.get('event_id') if isinstance(authorization, dict) else None
        try:
            opt_in = parse_operator_opt_in(self.operator_opt_in_raw)
            token = self.authority.validate()
            proposal_meta, patch_bytes = self.proposals.load(proposal_id)
            auth = validate_v2_authorization(
                authorization,
                expected_owner=expected_owner,
                expected_repository=expected_repository,
                expected_base_ref=expected_base_ref,
                expected_branch=expected_branch,
                expected_run=expected_run,
                proposal_meta=proposal_meta,
                now=ts,
            )
            event_id = auth['event_id']

            # Independently verify retained patch bytes, tree, diff, and workflow safety
            # BEFORE consuming replay or signing anything.
            if hashlib.sha256(patch_bytes).hexdigest() != auth['patch_sha256']:
                raise PublisherRefusal(FailureCategory.PATCH_MISMATCH, 'retained patch digest mismatch')

            self.git_fn('read-tree', auth['base'])
            self.git_fn('apply', '--cached', '--binary', '--whitespace=nowarn', '-', data=patch_bytes)
            recomputed_tree = self.git_fn('write-tree').decode('ascii').strip()
            if recomputed_tree != auth['candidate_tree']:
                raise PublisherRefusal(
                    FailureCategory.TREE_MISMATCH,
                    'recomputed candidate tree does not match authorized candidate_tree',
                )

            verify_candidate_diff(
                self.git_fn,
                base_oid=auth['base'],
                candidate_tree=recomputed_tree,
                approved_workflows=opt_in['approved_workflows'],
                approved_ci_tests=opt_in['approved_ci_tests'],
                expected_paths=auth['paths'],
            )

            # Ensure remote branch does not already exist (only signed new managed draft branch).
            existing_oid = self.remote_branch_oid_fn(auth['repository'], auth['branch'], token)
            if existing_oid is not None:
                raise PublisherRefusal(
                    FailureCategory.BRANCH_MISMATCH,
                    'managed draft branch already exists on remote',
                )

            # Durably consume the unique signed event ID once before signing/pushing.
            self.replays.consume_once(event_id, auth['expires'])

            try:
                signed_oid = self.sign_commit_fn(recomputed_tree, auth['base'], commit_message)
            except PublisherRefusal:
                raise
            except Exception as err:
                raise PublisherRefusal(
                    FailureCategory.SIGNING_UNAVAILABLE,
                    sanitize_text(str(err), (token, *self.authority.ordinary_tokens)),
                    retryable=True,
                ) from None

            if not (isinstance(signed_oid, str) and OID_RE.fullmatch(signed_oid)):
                raise PublisherRefusal(FailureCategory.SIGNING_UNAVAILABLE, 'invalid signed commit OID')

            state = {
                'status': 'push_pending',
                'proposal_id': proposal_id,
                'event_id': event_id,
                'repository': auth['repository'],
                'base_ref': auth['base_ref'],
                'base': auth['base'],
                'branch': auth['branch'],
                'signed_oid': signed_oid,
                'title': commit_message.splitlines()[0].strip(),
                'body': pr_body,
            }
            self.journal.write(proposal_id, state)

            return self._push_and_open_draft(state, token, ts)
        except PublisherRefusal as err:
            self.audit.record(
                outcome='refused',
                category=err.category,
                proposal_id=proposal_id,
                event_id=event_id,
                repository=expected_repository,
                branch=expected_branch,
                detail=str(err),
                now=ts,
            )
            raise

    def reconcile(self, *, proposal_id: str, now: int | None = None) -> dict:
        """Safely reconcile an uncertain publication recorded in the journal."""
        ts = int(time.time()) if now is None else int(now)
        state = self.journal.read(proposal_id)
        if state is None:
            raise PublisherRefusal(FailureCategory.INVALID_PROPOSAL, 'no publication journal entry found')
        if state.get('status') == 'published':
            return {
                'status': 'published',
                'proposal_id': proposal_id,
                'branch': state['branch'],
                'head': state['signed_oid'],
                'pr_url': state['pr_url'],
                'reconciled': True,
            }
        token = self.authority.validate()
        try:
            remote_oid = self.remote_branch_oid_fn(state['repository'], state['branch'], token)
            if state['status'] == 'push_pending':
                if remote_oid is None:
                    state['status'] = 'push_failed_clean'
                    self.journal.write(proposal_id, state)
                    raise PublisherRefusal(
                        FailureCategory.UNCERTAIN_PUBLICATION,
                        'remote branch absent; prior push did not land',
                        retryable=True,
                        extra={'push_confirmed': False},
                    )
                if remote_oid != state['signed_oid']:
                    raise PublisherRefusal(
                        FailureCategory.BRANCH_MISMATCH,
                        'remote branch points to an unexpected commit',
                    )
                state['status'] = 'branch_pushed'
                self.journal.write(proposal_id, state)

            if state['status'] == 'branch_pushed':
                if remote_oid != state['signed_oid']:
                    raise PublisherRefusal(
                        FailureCategory.BRANCH_MISMATCH,
                        'remote branch moved during reconciliation',
                    )
                return self._ensure_draft_pr(state, token, ts, reconciled=True)

            raise PublisherRefusal(
                FailureCategory.UNCERTAIN_PUBLICATION,
                f"cannot reconcile journal state {state.get('status')}",
            )
        except PublisherRefusal as err:
            self.audit.record(
                outcome='reconcile_refused',
                category=err.category,
                proposal_id=proposal_id,
                event_id=state.get('event_id'),
                repository=state.get('repository'),
                branch=state.get('branch'),
                detail=str(err),
                now=ts,
            )
            raise

    def _push_and_open_draft(self, state: dict, token: str, ts: int) -> dict:
        try:
            self.push_branch_fn(state['repository'], state['branch'], state['signed_oid'], token)
        except Exception as push_err:
            # Ambiguous push outcome: check whether the exact signed commit landed.
            remote_oid = self.remote_branch_oid_fn(state['repository'], state['branch'], token)
            if remote_oid != state['signed_oid']:
                if remote_oid is None:
                    state['status'] = 'push_failed_clean'
                    self.journal.write(state['proposal_id'], state)
                raise PublisherRefusal(
                    FailureCategory.UNCERTAIN_PUBLICATION,
                    sanitize_text(
                        f'push failed without confirmed landing: {push_err}',
                        (token, *self.authority.ordinary_tokens),
                    ),
                    retryable=True,
                    extra={'push_confirmed': False},
                ) from None
        state['status'] = 'branch_pushed'
        self.journal.write(state['proposal_id'], state)
        return self._ensure_draft_pr(state, token, ts, reconciled=False)

    def _ensure_draft_pr(self, state: dict, token: str, ts: int, *, reconciled: bool) -> dict:
        existing = self.find_draft_pr_fn(state['repository'], state['branch'], token)
        if existing is not None:
            if (
                existing.get('draft') is not True
                or existing.get('head') != state['signed_oid']
                or existing.get('base') != state['base_ref']
            ):
                raise PublisherRefusal(
                    FailureCategory.BRANCH_MISMATCH,
                    'existing PR does not match signed draft commit and base',
                )
            pr_url = existing['pr_url']
        else:
            try:
                created = self.create_draft_pr_fn(
                    repository=state['repository'],
                    head=state['branch'],
                    base=state['base_ref'],
                    title=state['title'],
                    body=state['body'],
                    draft=True,
                    token=token,
                )
            except Exception as err:
                raise PublisherRefusal(
                    FailureCategory.UNCERTAIN_PUBLICATION,
                    sanitize_text(
                        f'signed branch pushed, draft PR creation uncertain: {err}',
                        (token, *self.authority.ordinary_tokens),
                    ),
                    retryable=True,
                    extra={'push_confirmed': True, 'head': state['signed_oid']},
                ) from None
            pr_url = created['pr_url']

        confirmed = self.confirm_draft_pr_fn(state['repository'], pr_url, token)
        if (
            confirmed.get('draft') is not True
            or confirmed.get('branch') != state['branch']
            or confirmed.get('head') != state['signed_oid']
        ):
            raise PublisherRefusal(
                FailureCategory.UNCERTAIN_PUBLICATION,
                'confirmed draft PR head does not match signed commit',
            )

        state['status'] = 'published'
        state['pr_url'] = pr_url
        self.journal.write(state['proposal_id'], state)
        self.audit.record(
            outcome='published_reconciled' if reconciled else 'published',
            proposal_id=state['proposal_id'],
            event_id=state['event_id'],
            repository=state['repository'],
            branch=state['branch'],
            detail=pr_url,
            now=ts,
        )
        return {
            'status': 'published',
            'proposal_id': state['proposal_id'],
            'branch': state['branch'],
            'head': state['signed_oid'],
            'pr_url': pr_url,
            'reconciled': reconciled,
        }

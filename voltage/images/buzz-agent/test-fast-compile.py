"""Unit tests for fast coding-agent compiles: in-cluster sccache-ro/dep-proxy,
buzz-seed-cargo NVMe reflink seeding, and mold / base-image Dockerfile contracts."""
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import tomllib
import unittest

HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parents[2]


def load_module(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


buzz_env = load_module('buzz_env', HERE / 'buzz_env.py')
cache_mod = load_module('buzz_cache', HERE / 'cache.py')
seed_mod = load_module('buzz_seed_cargo', HERE / 'seed_cargo.py')


class ClusterCacheTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.cred_dir = Path(tmp.name) / 'creds'
        self.cred_dir.mkdir(mode=0o700)

    def enroll_depot(self):
        (self.cred_dir / 'depot.json').write_text(json.dumps({'organization': 'voltage-org'}))
        (self.cred_dir / 'depot-token').write_text('synthetic-depot-token\n')

    def test_in_cluster_sccache_and_dep_proxy_take_precedence_over_depot(self):
        self.enroll_depot()
        probed = []

        def fake_probe(url):
            probed.append(url)
            return True

        env = cache_mod.environment(
            base_env={
                'KUBERNETES_SERVICE_HOST': '10.96.0.1',
                'SCCACHE_WEBDAV_USERNAME': 'stale-user',
                'SCCACHE_WEBDAV_PASSWORD': 'stale-password',
            },
            probe=fake_probe,
            credential_directory=self.cred_dir,
        )
        self.assertEqual(env['SCCACHE_WEBDAV_ENDPOINT'], 'http://sccache-ro.order-up-ci.svc:8080')
        self.assertEqual(env['SCCACHE_WEBDAV_RW_MODE'], 'READ_ONLY')
        self.assertEqual(env['SCCACHE_IGNORE_SERVER_IO_ERROR'], '1')
        self.assertEqual(env['RUSTC_WRAPPER'], '/usr/local/bin/sccache')
        self.assertEqual(env['CARGO_INCREMENTAL'], '0')
        # Never leak Depot credentials to the unauthenticated internal sccache-ro proxy.
        self.assertNotIn('SCCACHE_WEBDAV_USERNAME', env)
        self.assertNotIn('SCCACHE_WEBDAV_PASSWORD', env)
        # Depot still configures Turbo & Go caches.
        self.assertEqual(env['DEPOT_TOKEN'], 'synthetic-depot-token')
        self.assertEqual(env['TURBO_TEAM'], 'voltage-org')
        self.assertEqual(env['GOCACHEPROG'], 'depot gocache --organization voltage-org')
        # dep-proxy wired for Cargo sparse, Go, npm, and PyPI.
        self.assertEqual(env['CARGO_REGISTRIES_CRATES_IO_PROTOCOL'], 'sparse')
        self.assertEqual(env['CARGO_SOURCE_CRATES_IO_REPLACE_WITH'], 'dep-proxy')
        self.assertEqual(
            env['CARGO_SOURCE_DEP_PROXY_REGISTRY'],
            'sparse+http://dep-proxy.order-up-ci.svc:8080/crates.io/',
        )
        self.assertIn('http://dep-proxy.order-up-ci.svc:8080/goproxy/', env['GOPROXY'])
        self.assertEqual(env['npm_config_registry'], 'http://dep-proxy.order-up-ci.svc:8080/npm/')
        self.assertEqual(env['PIP_INDEX_URL'], 'http://dep-proxy.order-up-ci.svc:8080/pypi/simple/')
        self.assertEqual(
            probed,
            [
                'http://sccache-ro.order-up-ci.svc:8080',
                'http://dep-proxy.order-up-ci.svc:8080',
            ],
        )

    def test_falls_back_to_depot_when_cluster_cache_unreachable(self):
        self.enroll_depot()
        env = cache_mod.environment(
            base_env={'KUBERNETES_SERVICE_HOST': '10.96.0.1'},
            probe=lambda _url: False,
            credential_directory=self.cred_dir,
        )
        self.assertEqual(env['SCCACHE_WEBDAV_ENDPOINT'], 'https://cache.depot.dev')
        self.assertEqual(env['SCCACHE_WEBDAV_USERNAME'], 'voltage-org')
        self.assertEqual(env['SCCACHE_WEBDAV_PASSWORD'], 'synthetic-depot-token')
        self.assertEqual(env['RUSTC_WRAPPER'], '/usr/local/bin/sccache')
        self.assertEqual(env['CARGO_INCREMENTAL'], '0')
        self.assertNotIn('CARGO_SOURCE_CRATES_IO_REPLACE_WITH', env)

    def test_explicit_env_endpoints_work_without_probing_and_reject_bad_urls(self):
        env = cache_mod.environment(
            base_env={
                'BUZZ_CI_SCCACHE_ENDPOINT': 'http://sccache-ro.order-up-ci.svc:8080/',
                'BUZZ_CI_DEP_PROXY_ENDPOINT': 'http://dep-proxy.order-up-ci.svc:8080/',
            },
            probe=lambda _url: (_ for _ in ()).throw(AssertionError('should not probe explicit endpoints')),
            credential_directory=self.cred_dir,
        )
        self.assertEqual(env['SCCACHE_WEBDAV_ENDPOINT'], 'http://sccache-ro.order-up-ci.svc:8080')
        self.assertEqual(
            env['CARGO_SOURCE_DEP_PROXY_REGISTRY'],
            'sparse+http://dep-proxy.order-up-ci.svc:8080/crates.io/',
        )

        for bad in ('ftp://bad:8080', 'http://user:pass@sccache:8080', 'http://sccache:8080?x=1', 'not a url'):
            with self.assertRaises(ValueError):
                cache_mod.environment(
                    base_env={'BUZZ_CI_SCCACHE_ENDPOINT': bad},
                    probe=lambda _url: False,
                    credential_directory=self.cred_dir,
                )

    def test_in_cluster_mbx_disables_sccache_and_keeps_learned_incremental(self):
        self.enroll_depot()
        probed = []

        def fake_probe(url):
            probed.append(url)
            return True

        env = cache_mod.environment(
            base_env={
                'KUBERNETES_SERVICE_HOST': '10.96.0.1',
                'BUZZ_MBX_ENABLE': '1',
                'RUSTC_WRAPPER': '/usr/local/bin/sccache',
                'CARGO_INCREMENTAL': '0',
                'SCCACHE_WEBDAV_ENDPOINT': 'http://sccache-ro.order-up-ci.svc:8080',
            },
            probe=fake_probe,
            credential_directory=self.cred_dir,
        )
        self.assertEqual(env['MBX_REMOTE_URL'], 'https://mbx-cache.order-up-ci.svc:8443')
        self.assertEqual(env['MBX_REMOTE_MODE'], 'read-only')
        self.assertEqual(env['MBX_LINKER'], 'path:/usr/bin/mold')
        self.assertEqual(env['BUZZ_MBX_ENABLE'], '1')
        self.assertNotIn('RUSTC_WRAPPER', env)
        self.assertNotIn('CARGO_INCREMENTAL', env)
        self.assertNotIn('SCCACHE_WEBDAV_ENDPOINT', env)
        # Depot still configures Turbo & Go caches, but does NOT overwrite Rust cache.
        self.assertEqual(env['DEPOT_TOKEN'], 'synthetic-depot-token')
        self.assertIn('https://mbx-cache.order-up-ci.svc:8443', probed)
        self.assertIn('http://dep-proxy.order-up-ci.svc:8080', probed)

    def test_disable_flag_skips_cluster_caches(self):
        self.enroll_depot()
        env = cache_mod.environment(
            base_env={
                'KUBERNETES_SERVICE_HOST': '10.96.0.1',
                'BUZZ_CI_CACHE_DISABLE': '1',
            },
            probe=lambda _url: (_ for _ in ()).throw(AssertionError('probe should be skipped')),
            credential_directory=self.cred_dir,
        )
        self.assertEqual(env['SCCACHE_WEBDAV_ENDPOINT'], 'https://cache.depot.dev')
        self.assertNotIn('CARGO_SOURCE_CRATES_IO_REPLACE_WITH', env)


class SeedCargoTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.seed_root = self.root / 'seeds'
        self.workspace = self.root / 'workspace'
        self.cargo_home = self.root / 'cargo-home'
        self.workspace.mkdir()
        self.cargo_home.mkdir()

    def test_remote_parsing_and_path_traversal_rejection(self):
        self.assertEqual(
            seed_mod.parse_repo_from_remote('https://github.com/voltagecloud/ghost-kitchen.git'),
            'voltagecloud/ghost-kitchen',
        )
        self.assertEqual(
            seed_mod.parse_repo_from_remote('git@github.com:voltagecloud/ghost-kitchen.git'),
            'voltagecloud/ghost-kitchen',
        )
        self.assertEqual(
            seed_mod.parse_repo_from_remote('ssh://git@github.com/voltagecloud/ghost-kitchen'),
            'voltagecloud/ghost-kitchen',
        )
        for bad in ('../escape', '/etc/passwd', 'a/b/c', 'owner/..', 'bad repo', ''):
            with self.assertRaises(ValueError):
                seed_mod.validate_repo_name(bad)

    def test_noop_when_seed_mount_absent(self):
        result = seed_mod.seed_workspace(
            workspace=self.workspace,
            seed_root=self.root / 'missing-seeds',
            repo='voltagecloud/ghost-kitchen',
            cargo_home=self.cargo_home,
        )
        self.assertFalse(result['seed_root_present'])
        self.assertFalse(result['seeded_target'])
        self.assertFalse(result['seeded_cargo_home'])

    def test_reflinks_dev_target_and_cargo_home_without_clobbering_existing(self):
        repo_seed = self.seed_root / 'voltagecloud/ghost-kitchen/dev'
        (repo_seed / 'target/debug').mkdir(parents=True)
        (repo_seed / 'target/debug/sentinel.rlib').write_text('compiled-dep')
        (repo_seed / 'cargo-home/registry/cache').mkdir(parents=True)
        (repo_seed / 'cargo-home/registry/cache/crate.crate').write_text('crate-bytes')
        (repo_seed / 'cargo-home/config.toml').write_text('# seed config\n')

        # Existing user cargo config must NOT be overwritten.
        (self.cargo_home / 'config.toml').write_text('# user config\n')

        commands = []
        real_run = subprocess.run

        def recording_run(cmd, **kwargs):
            commands.append(cmd)
            return real_run(cmd, **kwargs)

        res = seed_mod.seed_workspace(
            workspace=self.workspace,
            seed_root=self.seed_root,
            repo='voltagecloud/ghost-kitchen',
            cargo_home=self.cargo_home,
            runner=recording_run,
        )
        self.assertTrue(res['seeded_target'])
        self.assertTrue(res['seeded_cargo_home'])
        self.assertEqual((self.workspace / 'target/debug/sentinel.rlib').read_text(), 'compiled-dep')
        self.assertEqual((self.cargo_home / 'registry/cache/crate.crate').read_text(), 'crate-bytes')
        self.assertEqual((self.cargo_home / 'config.toml').read_text(), '# user config\n')
        self.assertTrue(any('--reflink=auto' in cmd for cmd in commands))

        # Second call without --force must NOT overwrite populated target/.
        (self.workspace / 'target/debug/sentinel.rlib').write_text('agent-edit')
        res2 = seed_mod.seed_workspace(
            workspace=self.workspace,
            seed_root=self.seed_root,
            repo='voltagecloud/ghost-kitchen',
            cargo_home=self.cargo_home,
        )
        self.assertFalse(res2['seeded_target'])
        self.assertEqual((self.workspace / 'target/debug/sentinel.rlib').read_text(), 'agent-edit')

        # --force refreshes target/.
        res3 = seed_mod.seed_workspace(
            workspace=self.workspace,
            seed_root=self.seed_root,
            repo='voltagecloud/ghost-kitchen',
            cargo_home=self.cargo_home,
            force=True,
        )
        self.assertTrue(res3['seeded_target'])
        self.assertEqual((self.workspace / 'target/debug/sentinel.rlib').read_text(), 'compiled-dep')

    def test_prefers_cargo_lock_hash_seed_and_respects_require_reflink(self):
        lock_bytes = b'version = 4\n'
        (self.workspace / 'Cargo.lock').write_bytes(lock_bytes)
        lock_sha = hashlib.sha256(lock_bytes).hexdigest()

        hashed = self.seed_root / 'voltagecloud/ghost-kitchen' / lock_sha / 'target'
        dev = self.seed_root / 'voltagecloud/ghost-kitchen/dev/target'
        hashed.mkdir(parents=True)
        dev.mkdir(parents=True)
        (hashed / 'marker').write_text('exact-lock')
        (dev / 'marker').write_text('dev-fallback')

        seen = []

        def fake_cp(cmd, **kwargs):
            seen.append(cmd)

        res = seed_mod.seed_workspace(
            workspace=self.workspace,
            seed_root=self.seed_root,
            repo='voltagecloud/ghost-kitchen',
            cargo_home=self.cargo_home,
            require_reflink=True,
            runner=fake_cp,
        )
        self.assertTrue(res['seeded_target'])
        self.assertEqual(res['target_src'], str(hashed))
        self.assertTrue(any('--reflink=always' in cmd for cmd in seen))


class DockerfileContractTests(unittest.TestCase):
    def test_rust_toolchain_mold_and_ci_base_invariants(self):
        toolchain = tomllib.loads((REPO_ROOT / 'rust-toolchain.toml').read_text())
        channel = toolchain['toolchain']['channel']

        buzz_agent_df = (HERE / 'Dockerfile').read_text()
        ci_rust_df = (REPO_ROOT / 'voltage/images/ci-base/rust/Dockerfile').read_text()
        ci_runner_df = (REPO_ROOT / 'voltage/images/ci-base/test-runner/Dockerfile').read_text()
        ci_rust_tools = (REPO_ROOT / 'voltage/images/ci-base/rust/install-tools.sh').read_text()
        ci_runner_tools = (REPO_ROOT / 'voltage/images/ci-base/test-runner/install-tools.sh').read_text()

        # Exact Rust toolchain version parity across rust-toolchain.toml, buzz-agent, and ci-rust.
        self.assertIn(f'FROM rust:{channel}-slim-trixie@sha256:', buzz_agent_df)
        self.assertIn(f'FROM rust:{channel}-slim-trixie@sha256:', ci_rust_df)

        # Native mold linker configured in both buzz-agent and ci-rust.
        for df in (buzz_agent_df, ci_rust_df):
            self.assertIn('mold', df)
            self.assertIn('-fuse-ld=mold', df)

        # buzz-agent packages buzz-seed-cargo and cargo-wrapper.sh and allows them through Dockerfile.dockerignore.
        self.assertIn('/usr/local/bin/buzz-seed-cargo', buzz_agent_df)
        self.assertIn('/usr/local/libexec/rustup/cargo', buzz_agent_df)
        self.assertIn('cargo-wrapper.sh /usr/local/bin/cargo', buzz_agent_df)
        dockerignore = (HERE / 'Dockerfile.dockerignore').read_text()
        self.assertIn('!voltage/images/buzz-agent/seed_cargo.py', dockerignore)
        self.assertIn('!voltage/images/buzz-agent/cargo-wrapper.sh', dockerignore)

        # ci-rust is repo-agnostic (no Cargo.lock / pnpm-lock.yaml baked in) and has required tools.
        ci_rust_instructions = '\n'.join(
            line for line in ci_rust_df.splitlines() if not line.lstrip().startswith('#')
        )
        self.assertNotIn('Cargo.lock', ci_rust_instructions)
        self.assertNotIn('pnpm-lock.yaml', ci_rust_instructions)
        self.assertIn('rustfmt clippy', ci_rust_instructions)
        self.assertIn('HELM_PLUGINS=/opt/helm/plugins', ci_rust_instructions)
        self.assertIn('order-up-source.env', ci_rust_instructions)
        for tool in ('cargo-deny', 'cargo-nextest', 'sccache', 'mbx', 'helm', 'helm-unittest', 'ct', 'hadolint', 'pgschema'):
            self.assertIn(tool, ci_rust_tools)
        self.assertIn('ORDER_UP_VERIFIER_MBX_SHIM_DIR=/usr/local/libexec/mbx', ci_rust_instructions)
        self.assertIn('/usr/local/libexec/mbx/cargo', buzz_agent_df)
        for pkg in ('postgresql-client', 'redis-tools', 'just', 'python3', 'ruby', 'mold'):
            self.assertIn(pkg, ci_rust_instructions)

        # ci-test-runner has ZERO rustc/cargo toolchain in its final stage and includes runtime tools.
        final_stage = '\n'.join(
            line for line in ci_runner_df.split('\nFROM ')[-1].splitlines()
            if not line.lstrip().startswith('#')
        )
        self.assertNotIn('rustc', final_stage)
        self.assertNotIn('/opt/rust', final_stage)
        self.assertNotIn('rustup', final_stage)
        self.assertIn('cargo-nextest', ci_runner_tools)
        self.assertIn('pgschema', ci_runner_tools)
        for pkg in ('postgresql-client', 'redis-tools', 'curl', 'jq', 'openssl', 'git', 'bash'):
            self.assertIn(pkg, final_stage)
        self.assertIn('ENTRYPOINT ["/usr/local/bin/order-up-verifier", "sandbox"]', final_stage)

    def test_buzz_agent_packages_workflow_publisher_alongside_job_git(self):
        buzz_agent_df = (HERE / 'Dockerfile').read_text().splitlines()
        dockerignore_lines = (HERE / 'Dockerfile.dockerignore').read_text().splitlines()

        self.assertIn(
            'COPY --chmod=0755 voltage/images/buzz-agent/job-git.py /usr/local/bin/buzz-job-git',
            buzz_agent_df,
        )
        self.assertIn(
            'COPY --chmod=0644 voltage/images/buzz-agent/workflow_publisher.py /usr/local/bin/workflow_publisher.py',
            buzz_agent_df,
        )
        self.assertIn('!voltage/images/buzz-agent/job-git.py', dockerignore_lines)
        self.assertIn('!voltage/images/buzz-agent/workflow_publisher.py', dockerignore_lines)


class BackendSafeCacheTests(unittest.TestCase):
    FAKE_RUSTC = {
        'release': '1.98.1',
        'commit_hash': '48a229ceaefd4985c50990b14116b6d856af0985',
        'host': 'aarch64-unknown-linux-gnu',
    }

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.seed_root = self.root / 'seeds'
        self.workspace = self.root / 'workspace'
        self.cargo_home = self.root / 'cargo-home'
        self.workspace.mkdir()
        self.cargo_home.mkdir()
        self.base_commit = self._init_git_workspace(
            self.workspace,
            'https://github.com/voltagecloud/backend.git',
        )

    def _git(self, path, *args):
        return subprocess.check_output(
            ['git', '-C', str(path), *args],
            stderr=subprocess.DEVNULL,
            text=True,
        ).strip()

    def _init_git_workspace(self, path, remote_url, *, cargo_toml=None, lib_rs=None):
        self._git(path, 'init', '-b', 'main')
        self._git(path, 'remote', 'add', 'origin', remote_url)
        (path / 'Cargo.toml').write_text(
            cargo_toml
            or '[package]\nname = "backend-fixture"\nversion = "0.1.0"\nedition = "2021"\n'
        )
        (path / 'Cargo.lock').write_text(
            '# This file is automatically @generated by Cargo.\nversion = 4\n\n'
            '[[package]]\nname = "backend-fixture"\nversion = "0.1.0"\n'
        )
        (path / 'src').mkdir(exist_ok=True)
        (path / 'src/lib.rs').write_text(
            lib_rs or 'pub fn answer() -> u32 { 42 }\n'
        )
        self._git(path, 'add', '.')
        self._git(
            path,
            '-c', 'user.name=Fixture',
            '-c', 'user.email=fixture@example.com',
            '-c', 'commit.gpgsign=false',
            'commit', '-m', 'initial',
        )
        return self._git(path, 'rev-parse', 'HEAD')

    def _write_backend_seed(self, *, meta_overrides=None, layout='by_lock', with_target=True, with_cargo_home=True):
        lock_sha = seed_mod.cargo_lock_sha256(self.workspace)
        if layout == 'by_lock':
            seed_dir = self.seed_root / 'voltagecloud/backend' / lock_sha
        else:
            seed_dir = self.seed_root / 'voltagecloud-backend'
        seed_dir.mkdir(parents=True, exist_ok=True)
        meta = {
            'schema_version': 1,
            'producer': 'order-up-verifier',
            'repository': 'voltagecloud/backend',
            'base_commit': self.base_commit,
            'cargo_lock_sha256': lock_sha,
            'rustc_release': self.FAKE_RUSTC['release'],
            'rustc_commit_hash': self.FAKE_RUSTC['commit_hash'],
            'target_triple': self.FAKE_RUSTC['host'],
            'linker': 'clang',
            'rustflags': '',
            'target_rustflags': '-C link-arg=-fuse-ld=mold',
            'profile_dev_debug': 'line-tables-only',
            'profile_test_debug': 'line-tables-only',
        }
        if meta_overrides:
            meta.update(meta_overrides)
        (seed_dir / 'seed-meta.json').write_text(json.dumps(meta))
        if with_target:
            (seed_dir / 'target/debug').mkdir(parents=True, exist_ok=True)
            (seed_dir / 'target/debug/sentinel.rlib').write_text('warm-compiled-artifact')
        if with_cargo_home:
            (seed_dir / 'cargo-home/registry/cache').mkdir(parents=True, exist_ok=True)
            (seed_dir / 'cargo-home/registry/cache/dep.crate').write_text('crate-bytes')
            (seed_dir / 'cargo-home/git/db').mkdir(parents=True, exist_ok=True)
            (seed_dir / 'cargo-home/git/db/repo').write_text('git-dep')
            # Sensitive / config files that must NEVER be imported.
            (seed_dir / 'cargo-home/config.toml').write_text('[net]\noffline = true\n')
            (seed_dir / 'cargo-home/credentials.toml').write_text('token = "must-never-copy"\n')
        return seed_dir

    def _base_env(self, **extra):
        env = {
            'PATH': os.environ.get('PATH', '/usr/bin:/bin'),
            'CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER': 'clang',
            'CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS': '-C link-arg=-fuse-ld=mold',
        }
        env.update(extra)
        return env

    def _copy_without_reflink_runner(self):
        """Copy runner that enforces `--reflink=always` was requested, then performs a local copy."""
        seen = []

        def runner(cmd, **kwargs):
            seen.append(list(cmd))
            if cmd[:1] == ['cp']:
                assert '--reflink=always' in cmd, f'expected --reflink=always in {cmd}'
                adjusted = ['--reflink=auto' if a == '--reflink=always' else a for a in cmd]
                return subprocess.run(adjusted, **kwargs)
            return subprocess.run(cmd, **kwargs)

        return runner, seen

    def test_missing_mount_is_harmless_skip(self):
        res = seed_mod.seed_backend_workspace(
            workspace=self.workspace,
            seed_root=self.root / 'missing-seeds',
            cargo_home=self.cargo_home,
            env=self._base_env(),
            rustc_info=self.FAKE_RUSTC,
        )
        self.assertEqual(res['status'], 'skip')
        self.assertEqual(res['reason'], 'no_seed_mount')
        self.assertFalse(res['seeded_target'])
        self.assertFalse(res['seeded_cargo_home'])
        self.assertIsInstance(res['duration_ms'], int)

    def test_unscoped_repo_is_skipped(self):
        other = self.root / 'ghost-kitchen'
        other.mkdir()
        self._init_git_workspace(other, 'https://github.com/voltagecloud/ghost-kitchen.git')
        self._write_backend_seed()
        res = seed_mod.seed_backend_workspace(
            workspace=other,
            seed_root=self.seed_root,
            cargo_home=self.cargo_home,
            env=self._base_env(),
            rustc_info=self.FAKE_RUSTC,
        )
        self.assertEqual(res['status'], 'skip')
        self.assertEqual(res['reason'], 'unscoped_repo')
        self.assertFalse((other / 'target').exists())

    def test_warm_hit_reflinks_target_and_allowlisted_cargo_home_only(self):
        self._write_backend_seed()
        runner, seen = self._copy_without_reflink_runner()
        res = seed_mod.seed_backend_workspace(
            workspace=self.workspace,
            seed_root=self.seed_root,
            cargo_home=self.cargo_home,
            env=self._base_env(),
            rustc_info=self.FAKE_RUSTC,
            runner=runner,
        )
        self.assertEqual(res['status'], 'hit')
        self.assertEqual(res['target_status'], 'hit')
        self.assertEqual(res['cargo_home_status'], 'hit')
        self.assertTrue(any('--reflink=always' in cmd for cmd in seen))
        self.assertEqual(
            (self.workspace / 'target/debug/sentinel.rlib').read_text(),
            'warm-compiled-artifact',
        )
        self.assertEqual(
            (self.cargo_home / 'registry/cache/dep.crate').read_text(),
            'crate-bytes',
        )
        self.assertEqual(
            (self.cargo_home / 'git/db/repo').read_text(),
            'git-dep',
        )
        # Never import config or credentials.
        self.assertFalse((self.cargo_home / 'config.toml').exists())
        self.assertFalse((self.cargo_home / 'credentials.toml').exists())

    def test_no_generic_latest_or_dev_or_foreign_fallback(self):
        # Populate latest/target and dev/target without valid seed-meta.json.
        for name in ('latest', 'dev'):
            d = self.seed_root / 'voltagecloud/backend' / name / 'target/debug'
            d.mkdir(parents=True)
            (d / 'stale.rlib').write_text('stale')
        # Also populate a foreign repo with valid-looking target.
        foreign = self.seed_root / 'voltagecloud/other/target/debug'
        foreign.mkdir(parents=True)
        (foreign / 'foreign.rlib').write_text('foreign')

        res = seed_mod.seed_backend_workspace(
            workspace=self.workspace,
            seed_root=self.seed_root,
            cargo_home=self.cargo_home,
            env=self._base_env(),
            rustc_info=self.FAKE_RUSTC,
        )
        self.assertEqual(res['status'], 'miss')
        self.assertFalse(res['seeded_target'])
        self.assertFalse((self.workspace / 'target').exists())

    def test_provenance_and_compatibility_mismatches_reject_target_and_fallback_to_deps(self):
        cases = [
            ('untrusted_producer', {'producer': 'unknown-bot'}, 'miss'),
            ('foreign_repo_seed', {'repository': 'voltagecloud/other'}, 'miss'),
            ('lockfile_mismatch', {'cargo_lock_sha256': '0' * 64}, 'dep_only'),
            ('toolchain_mismatch', {'rustc_release': '1.90.0'}, 'dep_only'),
            ('target_mismatch', {'target_triple': 'x86_64-unknown-linux-gnu'}, 'dep_only'),
            ('flags_mismatch', {'rustflags': '-C target-cpu=native'}, 'dep_only'),
            ('profile_mismatch', {'profile_dev_debug': 'full'}, 'dep_only'),
            ('base_commit_mismatch', {'base_commit': 'a' * 40}, 'dep_only'),
        ]
        for expected_reason, overrides, expected_status in cases:
            with self.subTest(expected_reason=expected_reason):
                with tempfile.TemporaryDirectory() as sub:
                    sub_root = Path(sub)
                    self.seed_root = sub_root / 'seeds'
                    ch = sub_root / 'cargo-home'
                    ch.mkdir()
                    target_dir = sub_root / 'target'
                    self._write_backend_seed(meta_overrides=overrides, layout='direct')
                    runner, _ = self._copy_without_reflink_runner()
                    res = seed_mod.seed_backend_workspace(
                        workspace=self.workspace,
                        seed_root=self.seed_root,
                        target_dir=target_dir,
                        cargo_home=ch,
                        env=self._base_env(),
                        rustc_info=self.FAKE_RUSTC,
                        runner=runner,
                    )
                    self.assertEqual(res['target_status'], 'miss')
                    self.assertEqual(res['target_reason'], expected_reason)
                    self.assertEqual(res['status'], expected_status)
                    self.assertFalse(target_dir.exists())
                    if expected_status == 'dep_only':
                        self.assertEqual(res['cargo_home_status'], 'hit')
                        self.assertTrue((ch / 'registry/cache/dep.crate').exists())
                        self.assertFalse((ch / 'credentials.toml').exists())

    def test_unsupported_reflink_skips_without_full_copy_or_partial_seed(self):
        self._write_backend_seed()

        def failing_reflink(cmd, **kwargs):
            if cmd[:1] == ['cp']:
                self.assertIn('--reflink=always', cmd)
                raise subprocess.CalledProcessError(1, cmd, stderr='cp: failed to clone: Operation not supported')
            return subprocess.run(cmd, **kwargs)

        res = seed_mod.seed_backend_workspace(
            workspace=self.workspace,
            seed_root=self.seed_root,
            cargo_home=self.cargo_home,
            env=self._base_env(),
            rustc_info=self.FAKE_RUSTC,
            runner=failing_reflink,
        )
        self.assertEqual(res['target_status'], 'skip')
        self.assertEqual(res['target_reason'], 'reflink_unsupported')
        self.assertFalse((self.workspace / 'target').exists())
        # No leftover staging directories.
        self.assertEqual(list(self.workspace.glob('.buzz-seed-stage-*')), [])

    def test_existing_populated_destination_and_symlink_destination_are_not_overwritten(self):
        self._write_backend_seed()
        runner, _ = self._copy_without_reflink_runner()

        # 1. Existing populated destination.
        (self.workspace / 'target/debug').mkdir(parents=True)
        (self.workspace / 'target/debug/existing.rlib').write_text('keep-me')
        res = seed_mod.seed_backend_workspace(
            workspace=self.workspace,
            seed_root=self.seed_root,
            cargo_home=self.cargo_home,
            env=self._base_env(),
            rustc_info=self.FAKE_RUSTC,
            runner=runner,
        )
        self.assertEqual(res['target_status'], 'skip')
        self.assertEqual(res['target_reason'], 'destination_populated')
        self.assertEqual((self.workspace / 'target/debug/existing.rlib').read_text(), 'keep-me')

        # 2. Symlink destination must be rejected.
        outside = self.root / 'outside'
        outside.mkdir()
        link_target = self.root / 'target-link'
        link_target.symlink_to(outside)
        res2 = seed_mod.seed_backend_workspace(
            workspace=self.workspace,
            seed_root=self.seed_root,
            target_dir=link_target,
            cargo_home=self.cargo_home,
            env=self._base_env(),
            rustc_info=self.FAKE_RUSTC,
            runner=runner,
        )
        self.assertEqual(res2['target_status'], 'skip')
        self.assertEqual(res2['target_reason'], 'unsafe_destination')
        self.assertEqual(list(outside.iterdir()), [])

    def test_compact_debug_preserves_explicit_env_cli_and_cargo_toml_settings(self):
        # Default: no explicit profile debug -> recommends line-tables-only.
        default_prof = seed_mod.effective_profile_settings(self.workspace, env={})
        self.assertEqual(
            default_prof['recommended_env'],
            {
                'CARGO_PROFILE_DEV_DEBUG': 'line-tables-only',
                'CARGO_PROFILE_TEST_DEBUG': 'line-tables-only',
            },
        )

        # Explicit dev env wins and test inherits dev (no TEST_DEBUG injection).
        env_prof = seed_mod.effective_profile_settings(
            self.workspace,
            env={'CARGO_PROFILE_DEV_DEBUG': 'full'},
        )
        self.assertEqual(env_prof['recommended_env'], {})
        self.assertEqual(env_prof['effective_dev_debug'], 'full')
        self.assertEqual(env_prof['effective_test_debug'], 'full')

        # Explicit test env alone still allows dev compact debug.
        test_only_prof = seed_mod.effective_profile_settings(
            self.workspace,
            env={'CARGO_PROFILE_TEST_DEBUG': '0'},
        )
        self.assertEqual(
            test_only_prof['recommended_env'],
            {'CARGO_PROFILE_DEV_DEBUG': 'line-tables-only'},
        )
        self.assertEqual(test_only_prof['effective_dev_debug'], 'line-tables-only')
        self.assertEqual(test_only_prof['effective_test_debug'], '0')

        # Explicit CLI --config wins for dev and preserves test inheritance.
        cli_prof = seed_mod.effective_profile_settings(
            self.workspace,
            env={},
            cli_args=['check', '--config', 'profile.dev.debug=0'],
        )
        self.assertEqual(cli_prof['recommended_env'], {})
        self.assertEqual(cli_prof['effective_dev_debug'], 'cli-override')
        self.assertEqual(cli_prof['effective_test_debug'], 'cli-override')

        # Inline TOML table syntax in --config also respected.
        cli_table_prof = seed_mod.effective_profile_settings(
            self.workspace,
            env={},
            cli_args=['test', '--config=profile.dev={debug=0}'],
        )
        self.assertEqual(cli_table_prof['recommended_env'], {})
        self.assertEqual(cli_table_prof['effective_dev_debug'], 'cli-override')
        self.assertEqual(cli_table_prof['effective_test_debug'], 'cli-override')

        # Explicit Cargo.toml [profile.dev] debug wins and test inherits it.
        manifest_ws = self.root / 'explicit-profile'
        manifest_ws.mkdir()
        (manifest_ws / 'Cargo.toml').write_text(
            '[package]\nname = "x"\nversion = "0.1.0"\nedition = "2021"\n\n'
            '[profile.dev]\ndebug = 0\n'
        )
        toml_prof = seed_mod.effective_profile_settings(manifest_ws, env={})
        self.assertEqual(toml_prof['recommended_env'], {})
        self.assertEqual(toml_prof['effective_dev_debug'], '0')
        self.assertEqual(toml_prof['effective_test_debug'], '0')

        # Explicit [profile.test] inherits = "release" does not get TEST_DEBUG injected.
        inherits_ws = self.root / 'inherits-profile'
        inherits_ws.mkdir()
        (inherits_ws / 'Cargo.toml').write_text(
            '[package]\nname = "x"\nversion = "0.1.0"\nedition = "2021"\n\n'
            '[profile.test]\ninherits = "release"\n'
        )
        inherits_prof = seed_mod.effective_profile_settings(inherits_ws, env={})
        self.assertEqual(
            inherits_prof['recommended_env'],
            {'CARGO_PROFILE_DEV_DEBUG': 'line-tables-only'},
        )
        self.assertEqual(inherits_prof['effective_test_debug'], 'inherits:release')

    def test_verify_source_invalidation_expands_untracked_directories(self):
        # 1. Untracked directory containing a new crate with Cargo.toml must trigger manifest_dirty.
        new_crate = self.workspace / 'crates/foo'
        (new_crate / 'src').mkdir(parents=True)
        (new_crate / 'Cargo.toml').write_text(
            '[package]\nname = "foo"\nversion = "0.1.0"\nedition = "2021"\n'
        )
        (new_crate / 'src/lib.rs').write_text('pub fn hi() {}\n')

        ok, reason, _ = seed_mod.verify_source_invalidation(self.workspace, self.base_commit)
        self.assertFalse(ok)
        self.assertEqual(reason, 'manifest_dirty')

        # End-to-end through seed_backend_workspace: rejects target reuse, falls back to dep_only.
        self._write_backend_seed()
        runner, _ = self._copy_without_reflink_runner()
        res = seed_mod.seed_backend_workspace(
            workspace=self.workspace,
            seed_root=self.seed_root,
            cargo_home=self.cargo_home,
            env=self._base_env(),
            rustc_info=self.FAKE_RUSTC,
            runner=runner,
        )
        self.assertEqual(res['target_status'], 'miss')
        self.assertEqual(res['target_reason'], 'manifest_dirty')
        self.assertEqual(res['status'], 'dep_only')
        self.assertFalse((self.workspace / 'target').exists())

        # 2. Untracked directory with only .rs files reports individual files for mtime freshening.
        (new_crate / 'Cargo.toml').unlink()
        ok2, reason2, changed2 = seed_mod.verify_source_invalidation(self.workspace, self.base_commit)
        self.assertTrue(ok2)
        self.assertEqual(reason2, 'ok')
        self.assertIn(new_crate / 'src/lib.rs', changed2)

    def test_cargo_wrapper_scopes_to_backend_and_preserves_cache_and_concurrency_env(self):
        fake_cargo = self.root / 'fake-cargo'
        fake_cargo.write_text(
            '#!/usr/bin/env python3\n'
            'import json, os, sys\n'
            'print(json.dumps({"argv": sys.argv[1:], "env": {\n'
            '  k: os.environ.get(k) for k in (\n'
            '    "CARGO_PROFILE_DEV_DEBUG", "CARGO_PROFILE_TEST_DEBUG",\n'
            '    "RUSTC_WRAPPER", "CARGO_BUILD_JOBS",\n'
            '    "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER",\n'
            '  )\n'
            '}}))\n'
        )
        fake_cargo.chmod(0o755)

        wrapper = HERE / 'cargo-wrapper.sh'
        base_env = {
            'PATH': os.environ.get('PATH', '/usr/bin:/bin'),
            'BUZZ_REAL_CARGO': str(fake_cargo),
            'BUZZ_SEED_CARGO_BIN': str(HERE / 'seed_cargo.py'),
            'BUZZ_CARGO_SEED_ROOT': str(self.root / 'missing-seeds'),
            'RUSTC_WRAPPER': '/usr/local/bin/sccache',
            'CARGO_BUILD_JOBS': '1',
            'CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER': 'clang',
        }

        # Backend compiling command gets compact debug info and preserves all other env.
        proc = subprocess.run(
            [str(wrapper), 'check', '-p', 'backend-fixture'],
            cwd=self.workspace,
            env=base_env,
            capture_output=True, text=True, check=True,
        )
        out = json.loads(proc.stdout)
        self.assertEqual(out['argv'], ['check', '-p', 'backend-fixture'])
        self.assertEqual(out['env']['CARGO_PROFILE_DEV_DEBUG'], 'line-tables-only')
        self.assertEqual(out['env']['CARGO_PROFILE_TEST_DEBUG'], 'line-tables-only')
        self.assertEqual(out['env']['RUSTC_WRAPPER'], '/usr/local/bin/sccache')
        self.assertEqual(out['env']['CARGO_BUILD_JOBS'], '1')
        self.assertEqual(out['env']['CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER'], 'clang')

        # Non-backend repo (ghost-kitchen) is completely unaffected, even with
        # a secondary remote or comment mentioning voltagecloud/backend.
        other = self.root / 'other-repo'
        other.mkdir()
        self._init_git_workspace(other, 'https://github.com/voltagecloud/ghost-kitchen.git')
        self._git(other, 'remote', 'add', 'upstream', 'https://github.com/voltagecloud/backend.git')
        with (other / '.git/config').open('a') as cfg:
            cfg.write('# see https://github.com/voltagecloud/backend.git\n')
        proc_other = subprocess.run(
            [str(wrapper), 'check'],
            cwd=other,
            env=base_env,
            capture_output=True, text=True, check=True,
        )
        out_other = json.loads(proc_other.stdout)
        self.assertIsNone(out_other['env']['CARGO_PROFILE_DEV_DEBUG'])
        self.assertIsNone(out_other['env']['CARGO_PROFILE_TEST_DEBUG'])

        # Calling seed_cargo.py --exec-backend-cargo directly on a non-backend
        # repo also re-checks origin and leaves env/target untouched.
        proc_direct = subprocess.run(
            [
                sys.executable, str(HERE / 'seed_cargo.py'),
                '--exec-backend-cargo',
                '--real-cargo', str(fake_cargo),
                '--workspace', str(other),
                '--seed-root', str(self.seed_root),
                '--', 'check',
            ],
            cwd=other,
            env=base_env,
            capture_output=True, text=True, check=True,
        )
        out_direct = json.loads(proc_direct.stdout)
        self.assertIsNone(out_direct['env']['CARGO_PROFILE_DEV_DEBUG'])
        self.assertIsNone(out_direct['env']['CARGO_PROFILE_TEST_DEBUG'])
        self.assertFalse((other / 'target').exists())

    def test_job_git_install_triggers_unprivileged_backend_seed_only_for_backend(self):
        import runpy
        job_git = runpy.run_path(str(HERE / 'job-git.py'))
        invocations = []
        fake_helper = self.root / 'fake-seed-helper'
        log_file = self.root / 'seed-log.json'
        fake_helper.write_text(
            '#!/usr/bin/env python3\n'
            f'import json, sys; open({str(log_file)!r}, "a").write(json.dumps(sys.argv[1:]) + "\\n")\n'
        )
        fake_helper.chmod(0o755)

        prev = os.environ.get('BUZZ_SEED_CARGO_BIN')
        os.environ['BUZZ_SEED_CARGO_BIN'] = str(fake_helper)
        try:
            job_git['_maybe_seed_backend'](
                self.workspace,
                {'repository': 'voltagecloud/ghost-kitchen', 'head': self.base_commit},
            )
            self.assertFalse(log_file.exists())

            job_git['_maybe_seed_backend'](
                self.workspace,
                {'repository': 'voltagecloud/backend', 'head': self.base_commit},
            )
            invocations = [json.loads(line) for line in log_file.read_text().splitlines()]
        finally:
            if prev is None:
                os.environ.pop('BUZZ_SEED_CARGO_BIN', None)
            else:
                os.environ['BUZZ_SEED_CARGO_BIN'] = prev

        self.assertEqual(len(invocations), 1)
        self.assertIn('--backend-safe', invocations[0])
        self.assertIn('voltagecloud/backend', invocations[0])
        self.assertIn(self.base_commit, invocations[0])


class BackendRealCargoFixtureTests(unittest.TestCase):
    """End-to-end offline Rust Cargo fixture exercising cold, warm, and post-warm edits."""

    @staticmethod
    def _real_cargo_env():
        env = dict(os.environ)
        if Path('/opt/rustup').is_dir():
            env.setdefault('RUSTUP_HOME', '/opt/rustup')
        return env

    @classmethod
    def _has_real_cargo(cls):
        try:
            proc = subprocess.run(
                ['rustc', '-vV'],
                capture_output=True, text=True, check=False, env=cls._real_cargo_env(),
            )
            return proc.returncode == 0
        except OSError:
            return False

    def _make_crate_repo(self, path, value=42):
        path.mkdir(parents=True, exist_ok=True)
        subprocess.run(['git', '-C', str(path), 'init', '-b', 'main'], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        subprocess.run(['git', '-C', str(path), 'remote', 'add', 'origin', 'https://github.com/voltagecloud/backend.git'], check=True)
        (path / 'Cargo.toml').write_text(
            '[package]\nname = "warm-fixture"\nversion = "0.1.0"\nedition = "2021"\n'
        )
        (path / 'src').mkdir()
        (path / 'src/lib.rs').write_text(
            f'pub fn value() -> u32 {{ {value} }}\n'
            f'#[test] fn checks_value() {{ assert_eq!(value(), {value}); }}\n'
        )
        subprocess.run(
            ['cargo', 'generate-lockfile', '--offline'],
            cwd=path, env=self._real_cargo_env(), check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        subprocess.run(['git', '-C', str(path), 'add', '.'], check=True)
        subprocess.run(
            ['git', '-C', str(path), '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.com',
             '-c', 'commit.gpgsign=false', 'commit', '-m', 'init'],
            check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        return subprocess.check_output(['git', '-C', str(path), 'rev-parse', 'HEAD'], text=True).strip()

    def test_cold_warm_and_changed_local_code_after_warm_start(self):
        if not self._has_real_cargo():
            self.skipTest('real rustc/cargo required')
        # Use /home/agent if writable (XFS supports real reflinks) else default temp dir.
        base_tmp = Path('/home/agent') if os.access('/home/agent', os.W_OK) else None
        with tempfile.TemporaryDirectory(prefix='.buzz-cargo-fixture-', dir=base_tmp) as tmp:
            root = Path(tmp)
            env = self._real_cargo_env()
            env['CARGO_HOME'] = str(root / 'cargo-home')
            env['CARGO_INCREMENTAL'] = '0'
            env['CARGO_BUILD_JOBS'] = '1'
            env.pop('RUSTC_WRAPPER', None)
            (root / 'cargo-home').mkdir()

            # Check whether this filesystem supports reflinks.
            probe_src = root / 'probe-src'
            probe_dst = root / 'probe-dst'
            probe_src.write_text('x')
            reflink_ok = subprocess.run(
                ['cp', '--reflink=always', str(probe_src), str(probe_dst)],
                capture_output=True, check=False,
            ).returncode == 0
            if not reflink_ok:
                self.skipTest('filesystem does not support reflinks')

            # 1. Build seed workspace with compact debug info.
            seed_ws = root / 'seed-ws'
            base_commit = self._make_crate_repo(seed_ws, value=42)
            seed_env = dict(
                env,
                CARGO_PROFILE_DEV_DEBUG='line-tables-only',
                CARGO_PROFILE_TEST_DEBUG='line-tables-only',
            )
            subprocess.run(
                ['cargo', 'test', '--offline', '--quiet'],
                cwd=seed_ws, env=seed_env, check=True, capture_output=True,
            )

            # Package trusted read-only seed layout.
            rustc_info = seed_mod.detect_rustc_info(env=env)
            self.assertIsNotNone(rustc_info)
            lock_sha = seed_mod.cargo_lock_sha256(seed_ws)
            fp = seed_mod.compute_build_fingerprint(seed_ws, env=seed_env, rustc_info=rustc_info)
            seed_root = root / 'seeds'
            seed_entry = seed_root / 'voltagecloud/backend' / lock_sha
            seed_entry.mkdir(parents=True)
            subprocess.run(['cp', '-a', '--reflink=always', str(seed_ws / 'target'), str(seed_entry / 'target')], check=True)
            (seed_entry / 'seed-meta.json').write_text(json.dumps({
                'schema_version': 1,
                'producer': 'order-up-verifier',
                'repository': 'voltagecloud/backend',
                'base_commit': base_commit,
                **fp,
            }))

            # 2. Cold build (no seed mount) via cargo-wrapper.sh.
            cold_ws = root / 'cold-ws'
            subprocess.run(['git', 'clone', '--quiet', str(seed_ws), str(cold_ws)], check=True)
            subprocess.run(['git', '-C', str(cold_ws), 'remote', 'set-url', 'origin', 'https://github.com/voltagecloud/backend.git'], check=True)
            real_cargo = subprocess.check_output(['which', 'cargo'], text=True, env=env).strip()
            wrapper = str(HERE / 'cargo-wrapper.sh')
            cold_env = dict(
                env,
                BUZZ_REAL_CARGO=real_cargo,
                BUZZ_SEED_CARGO_BIN=str(HERE / 'seed_cargo.py'),
                BUZZ_CARGO_SEED_ROOT=str(root / 'no-mount'),
            )
            cold_proc = subprocess.run(
                [wrapper, 'test', '--offline', '--quiet'],
                cwd=cold_ws, env=cold_env, capture_output=True, text=True, check=True,
            )
            self.assertEqual(cold_proc.returncode, 0)

            # 3. Warm build via cargo-wrapper.sh against the trusted RO seed.
            warm_ws = root / 'warm-ws'
            subprocess.run(['git', 'clone', '--quiet', str(seed_ws), str(warm_ws)], check=True)
            subprocess.run(['git', '-C', str(warm_ws), 'remote', 'set-url', 'origin', 'https://github.com/voltagecloud/backend.git'], check=True)
            warm_env = dict(
                env,
                BUZZ_REAL_CARGO=real_cargo,
                BUZZ_SEED_CARGO_BIN=str(HERE / 'seed_cargo.py'),
                BUZZ_CARGO_SEED_ROOT=str(seed_root),
            )
            warm_proc = subprocess.run(
                [wrapper, 'test', '--offline', '--quiet'],
                cwd=warm_ws, env=warm_env, capture_output=True, text=True, check=True,
            )
            self.assertIn('buzz-seed-cargo: status=hit', warm_proc.stderr)

            # 4. Changed local code immediately after warm start must recompile (no stale build!).
            (warm_ws / 'src/lib.rs').write_text(
                'pub fn value() -> u32 { 99 }\n'
                '#[test] fn checks_value() { assert_eq!(value(), 42); }\n'
            )
            fail_proc = subprocess.run(
                [wrapper, 'test', '--offline', '--quiet'],
                cwd=warm_ws, env=warm_env, capture_output=True, text=True, check=False,
            )
            self.assertNotEqual(fail_proc.returncode, 0, 'stale warm artifact masked changed source code!')

            # Fix test assertion to match the new local code -> must pass.
            (warm_ws / 'src/lib.rs').write_text(
                'pub fn value() -> u32 { 99 }\n'
                '#[test] fn checks_value() { assert_eq!(value(), 99); }\n'
            )
            pass_proc = subprocess.run(
                [wrapper, 'test', '--offline', '--quiet'],
                cwd=warm_ws, env=warm_env, capture_output=True, text=True, check=True,
            )
            self.assertEqual(pass_proc.returncode, 0)


if __name__ == '__main__':
    unittest.main()

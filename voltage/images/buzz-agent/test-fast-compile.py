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

        # buzz-agent packages buzz-seed-cargo and allows it through Dockerfile.dockerignore.
        self.assertIn('/usr/local/bin/buzz-seed-cargo', buzz_agent_df)
        self.assertIn('!voltage/images/buzz-agent/seed_cargo.py', (HERE / 'Dockerfile.dockerignore').read_text())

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


if __name__ == '__main__':
    unittest.main()

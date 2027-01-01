"""Check runner contracts without a Rust build or access to a database."""
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib
import unittest
from unittest.mock import Mock, patch

import database_scope
import local_services


class DatabaseScope(unittest.TestCase):
    agent = "crates/buzz-sandbox-reaper/src/routing.rs"
    cli = "crates/buzz-cli/src/main.rs"

    def setUp(self):
        self.packages = [{"name": p, "dependencies": []} for p in database_scope.AGENTS]

    def test_shared_inputs_require_both_jobs(self):
        for path in ["Cargo.lock", "crates/buzz-core/src/lib.rs", ".config/nextest.toml",
                     "migrations/001.sql", "crates/buzz-cli/Cargo.toml", "crates/new/src/lib.rs"]:
            self.assertEqual(database_scope.scope([self.agent, path]), {})
        self.assertEqual(database_scope.scope([]), {})

    def test_dependency_or_new_database_test_keeps_coverage(self):
        for consumer in ["buzz-relay", "buzz-cli"]:
            packages = self.packages + [{"name": consumer, "dependencies": [{"name": "buzz-agent"}]}]
            self.assertFalse(database_scope.isolated(packages))
        self.assertFalse(database_scope.isolated(self.packages[1:]))
        with patch("subprocess.check_output", side_effect=[
            json.dumps({"packages": self.packages}), b"buzz-agent\n",
        ]):
            self.assertEqual(database_scope.scope([self.agent]), {})

    def test_worker_only_and_cli_changes(self):
        for paths, skip_integration in [([self.agent], True), ([self.cli, self.agent], False)]:
            with patch("subprocess.check_output", side_effect=[
                json.dumps({"packages": self.packages}), b"",
            ]):
                self.assertEqual(database_scope.scope(paths), {
                    "skip_postgres": True, "skip_integration": skip_integration,
                })


class Enrollment(unittest.TestCase):
    def test_registry_and_verification_use_the_same_repository(self):
        root = Path(__file__).resolve().parents[2]
        registry = tomllib.loads((root / "deploy/order-up/projects.example.toml").read_text())
        target = registry["targets"]["ghost-kitchen"]
        self.assertEqual(target["branch"], "main")
        self.assertEqual(target["status_context"], "order-up/verification")
        repo = target["repository"]
        cargo = tomllib.loads((root / "Cargo.toml").read_text())
        self.assertEqual(cargo["workspace"]["package"]["repository"], f"https://github.com/{repo}")
        workflows = root / ".github/workflows"
        verifier = (workflows / "order-up-verifier.yml").read_text()
        self.assertIn(f"github.repository == '{repo}'", verifier)
        jobs = [line.strip() for path in workflows.glob("*.yml")
                for line in path.read_text().splitlines()]
        self.assertEqual(jobs.count("name: CI Result"), 1)
        manifest = tomllib.loads((root / ".order-up.toml").read_text())
        for stage in manifest["stages"].values():
            for arg in stage["argv"]:
                if arg.startswith("scripts/"):
                    self.assertTrue((root / arg).is_file(), arg)

    def test_order_up_manifest_dag_and_templates(self):
        root = Path(__file__).resolve().parents[2]
        manifest = tomllib.loads((root / ".order-up.toml").read_text())
        stages = manifest["stages"]
        # Matches order-up-controller MAX_STAGES.
        self.assertLessEqual(len(stages), 16)

        allowed_templates = {"ci-rust", "ci-test-runner", "ci-test-services", "ci-rust-warmer"}
        for name, stage in stages.items():
            template = stage.get("sandbox_template")
            self.assertIn(template, allowed_templates, f"stage {name} template {template!r}")
            self.assertIs(stage.get("parallel_sandbox"), True, f"stage {name} should allow parallel_sandbox")
            for dep in stage.get("depends_on", []):
                self.assertIn(dep, stages, f"stage {name} depends on unknown stage {dep}")

        # Verify DAG acyclicity via Kahn's algorithm.
        in_degree = {name: len(stage.get("depends_on", [])) for name, stage in stages.items()}
        dependents = {name: [] for name in stages}
        for name, stage in stages.items():
            for dep in stage.get("depends_on", []):
                dependents[dep].append(name)
        queue = [name for name, deg in in_degree.items() if deg == 0]
        visited = 0
        while queue:
            cur = queue.pop()
            visited += 1
            for nxt in dependents[cur]:
                in_degree[nxt] -= 1
                if in_degree[nxt] == 0:
                    queue.append(nxt)
        self.assertEqual(visited, len(stages), "stage DAG contains a cycle")

        # Verify Stage A -> Stage B artifact handoff and path superset invariants.
        build = stages["build-tests"]
        self.assertEqual(build["sandbox_template"], "ci-rust")
        self.assertEqual(build["produces_artifact"], "nextest-ci")
        build_paths = set(build["paths"])

        expected_consumers = {
            "unit": "ci-test-runner",
            "postgres-buzz-db": "ci-test-services",
            "postgres-other": "ci-test-services",
            "integration": "ci-test-services",
        }
        for consumer, expected_template in expected_consumers.items():
            stage = stages[consumer]
            self.assertEqual(stage["sandbox_template"], expected_template)
            self.assertIn("build-tests", stage["depends_on"])
            self.assertEqual(stage["consumes_artifact"], "nextest-ci")
            self.assertTrue(
                set(stage["paths"]).issubset(build_paths),
                f"{consumer}.paths must be a subset of build-tests.paths",
            )

        # Verify main-only cache warmer never triggers on PR verification/quick.
        warmer = stages["cache-warm"]
        self.assertEqual(warmer["sandbox_template"], "ci-rust-warmer")
        self.assertFalse(set(warmer["trigger"]) & {"quick", "verification"})

        # Verify full Helm chart stage parity.
        self.assertIn("scripts/ci/helm-full.sh", stages["helm-chart"]["argv"])

    def test_nextest_config_bundles_helper_binaries(self):
        root = Path(__file__).resolve().parents[2]
        nextest = tomllib.loads((root / ".config/nextest.toml").read_text())
        includes = nextest["profile"]["default"]["archive"]["include"]
        paths = {entry["path"] for entry in includes}
        self.assertTrue({"ci/buzz-relay", "ci/buzz", "ci/git-credential-nostr"}.issubset(paths))
        for entry in includes:
            self.assertEqual(entry["relative-to"], "target")
            self.assertEqual(entry["on-missing"], "ignore")


class Stages(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        shutil.copytree(Path(__file__).parent, self.root / "scripts/ci")
        self.log = self.root / "commands"
        self.stub("cargo", """#!/usr/bin/env python3
import json, os, sys
with open('commands', 'a') as out:
    print(json.dumps(sys.argv[1:]), file=out)
sys.exit(int(os.environ.get('FAIL_CARGO', 0)))
""")
        self.stub("scripts/test-ensure-local-relay-key.sh", "#!/bin/sh\nexit 0")
        self.stub("scripts/postgres-test-packages.sh",
                  '#!/bin/sh\nprintf "%s\\n" "$PACKAGES"\nexit "${FAIL_SCAN:-0}"')
        self.stub("scripts/postgres-test-run.sh", '#!/bin/sh\nexec cargo wrapper "$@"')

    def stub(self, name, contents):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(contents + "\n")
        path.chmod(0o755)
        return path

    def stage(self, script, *args, status=0, path_override=None, stderr_contains=None, **env):
        self.log.write_text("")
        path_val = path_override if path_override is not None else f"{self.root}:{os.environ['PATH']}"
        result = subprocess.run(
            ["bash", f"scripts/ci/{script}.sh", *args], cwd=self.root,
            env={"PATH": path_val, **env},
            text=True, capture_output=True,
        )
        self.assertEqual(result.returncode, status, result.stderr)
        if stderr_contains is not None:
            self.assertIn(stderr_contains, result.stderr)
        return [json.loads(line) for line in self.log.read_text().splitlines()]

    def test_scoped_unit(self):
        calls = self.stage("unit", "order-up", ORDER_UP_TIER="quick",
                           ORDER_UP_PACKAGES="buzz-core buzz-auth buzz-cli sprig")
        self.assertEqual(len(calls), 5)
        self.assertIn("--package=buzz-core", calls[0])
        self.assertIn("--package=buzz-auth", calls[0])
        self.assertIn("mesh_jwks_proxy", calls[1])
        self.assertIn("--package=buzz-cli", calls[2])
        self.assertEqual(calls[3], ["test", "--locked", "-p", "buzz-auth", "--doc"])
        self.assertIn("--no-tests=pass", calls[4])
        self.assertFalse(any("--no-tests=pass" in args for args in calls[:4]))

    def test_full_fallback_and_fail_fast(self):
        full = self.stage("unit", "full")
        self.assertEqual(sum(args[0] == "nextest" for args in full), 10)
        self.assertEqual([args for args in full if "--doc" in args], self.stage("doctests", "full"))
        self.assertTrue(all("--locked" in args for args in full))
        for tier, packages in [("pr", ""), ("scheduled", "buzz-core"),
                               ("scoped", "sprig buzz-relay"), ("quick", "unknown")]:
            self.assertEqual(self.stage("unit", "order-up", ORDER_UP_TIER=tier,
                                        ORDER_UP_PACKAGES=packages), full)
        self.assertEqual(self.stage("unit", "full", status=9, FAIL_CARGO="9"), full[:1])

    def test_compile_fail_examples_are_in_the_full_selection(self):
        command, = self.stage("doctests", "full")
        self.assertEqual(command[:2], ["test", "--locked"])
        self.assertEqual(command[-1], "--doc")
        crates = Path(__file__).resolve().parents[2] / "crates"
        required = {path.relative_to(crates).parts[0] for path in crates.glob("*/src/**/*.rs")
                    if "```compile_fail" in path.read_text()}
        self.assertTrue(required)
        self.assertEqual(required - set(command[3:-1:2]), set())
        self.stage("doctests", "full", status=9, FAIL_CARGO="9")

    def test_scoped_doctests_match_before_and_without_archiving(self):
        for script in ["build-archive", "unit"]:
            with self.subTest(script=script):
                calls = self.stage(script, "order-up", ORDER_UP_TIER="pr",
                                   ORDER_UP_PACKAGES="buzz-sdk buzz-core buzz-acp buzz-backend-kubernetes")
                self.assertEqual([args for args in calls if "--doc" in args], [
                    ["test", "--locked", "-p", "buzz-acp", "-p", "buzz-backend-kubernetes",
                     "-p", "buzz-sdk", "--doc"]])
                calls = self.stage(script, "order-up", ORDER_UP_TIER="quick", ORDER_UP_PACKAGES="buzz-core")
                self.assertFalse(any("--doc" in args for args in calls))

    def test_unit_archive_mode_zero_compile_and_zero_cargo(self):
        archive = self.root / "target/ci/nextest-ci.tar.zst"
        archive.parent.mkdir(parents=True, exist_ok=True)
        archive.write_bytes(b"stub-archive")

        # Full archive run uses a single nextest invocation with zero --locked or --doc.
        full_calls = self.stage("unit", "--archive", "full", ORDER_UP_ARTIFACT_IN=str(archive))
        self.assertEqual(len(full_calls), 1)
        self.assertIn("--archive-file", full_calls[0])
        self.assertIn(str(archive), full_calls[0])
        self.assertIn("--workspace-remap", full_calls[0])
        self.assertNotIn("--locked", full_calls[0])
        self.assertNotIn("--doc", full_calls[0])
        self.assertIn("package(buzz-relay)", full_calls[0][-1])
        self.assertIn("binary(=boot_lifecycle)", full_calls[0][-1])

        # Scoped archive run selects only requested packages plus empty_ok --no-tests=pass.
        scoped_calls = self.stage(
            "unit", "--archive", "order-up",
            ORDER_UP_TIER="scoped",
            ORDER_UP_PACKAGES="buzz-core buzz-auth sprig",
            ORDER_UP_ARTIFACT_IN=str(archive),
        )
        self.assertEqual(len(scoped_calls), 2)
        self.assertIn("package(buzz-core)", scoped_calls[0][-1])
        self.assertIn("binary(=mesh_jwks_proxy)", scoped_calls[0][-1])
        self.assertNotIn("package(buzz-relay)", scoped_calls[0][-1])
        self.assertIn("--no-tests=pass", scoped_calls[1])
        self.assertIn("package(sprig)", scoped_calls[1][-1])

        # Works inside ci-test-runner when cargo is completely absent and only cargo-nextest exists.
        no_cargo_bin = self.root / "no-cargo-bin"
        no_cargo_bin.mkdir()
        (no_cargo_bin / "python3").symlink_to(sys.executable)
        for tool in ("bash", "sh", "dirname"):
            found = shutil.which(tool)
            if found:
                (no_cargo_bin / tool).symlink_to(found)
        cn = no_cargo_bin / "cargo-nextest"
        cn.write_text(f"""#!/usr/bin/env python3
import json, sys
with open({str(self.log)!r}, 'a') as out:
    print(json.dumps(['cargo-nextest', *sys.argv[1:]]), file=out)
""")
        cn.chmod(0o755)
        zero_cargo = self.stage(
            "unit", "--archive", "order-up",
            path_override=str(no_cargo_bin),
            ORDER_UP_TIER="scoped",
            ORDER_UP_PACKAGES="buzz-core",
            ORDER_UP_ARTIFACT_IN=str(archive),
        )
        self.assertEqual(len(zero_cargo), 1)
        self.assertEqual(zero_cargo[0][:3], ["cargo-nextest", "nextest", "run"])
        self.assertIn("--archive-file", zero_cargo[0])

        # Missing archive fails fast.
        self.stage("unit", "--archive", "full", status=1,
                   ORDER_UP_ARTIFACT_IN=str(self.root / "missing.tar.zst"))

    def test_clippy_scope(self):
        scoped = self.stage("clippy", "order-up", ORDER_UP_TIER="pr",
                            ORDER_UP_PACKAGES="buzz-core buzz-auth")[0]
        self.assertIn("--package=buzz-auth", scoped)
        self.assertIn("--package=buzz-core", scoped)
        self.assertNotIn("--workspace", scoped)
        self.assertIn("--workspace", self.stage("clippy", "order-up")[0])

    def test_postgres_partition(self):
        packages = "buzz-admin\nbuzz-db\nbuzz-search"
        for lane, expected in [("buzz-db", ["buzz-db"]), ("other", ["buzz-admin", "buzz-search"])]:
            call, = self.stage("postgres", lane, PACKAGES=packages)
            self.assertEqual(call, ["wrapper", "--locked", "--cargo-profile", "ci",
                                    *[arg for pkg in expected for arg in ("-p", pkg)],
                                    "--lib", "--tests"])
            self.assertEqual(self.stage("postgres", lane, status=1, PACKAGES=""), [])
            self.assertEqual(self.stage("postgres", lane, status=5,
                                        PACKAGES=packages, FAIL_SCAN="5"), [])

    def test_postgres_scoping_and_archive_mode(self):
        packages = "buzz-admin\nbuzz-db\nbuzz-search"
        archive = self.root / "target/ci/nextest-ci.tar.zst"
        archive.parent.mkdir(parents=True, exist_ok=True)
        archive.write_bytes(b"stub-archive")

        # Scoped PR touching only buzz-admin: buzz-db lane skips cleanly with exit 0;
        # other lane runs only buzz-admin from archive with default() filter.
        self.assertEqual(
            self.stage("postgres", "--archive", "buzz-db",
                       PACKAGES=packages, ORDER_UP_TIER="scoped",
                       ORDER_UP_PACKAGES="buzz-core buzz-admin",
                       ORDER_UP_ARTIFACT_IN=str(archive)),
            [],
        )
        other_call, = self.stage(
            "postgres", "--archive", "other",
            PACKAGES=packages, ORDER_UP_TIER="scoped",
            ORDER_UP_PACKAGES="buzz-core buzz-admin",
            ORDER_UP_ARTIFACT_IN=str(archive),
        )
        self.assertEqual(
            other_call,
            [
                "wrapper",
                "--archive-file", str(archive),
                "--workspace-remap", ".",
                "-E", "default() & (package(buzz-admin)) & (kind(lib) | kind(test))",
            ],
        )

        # Full tier runs all packages in the lane from the archive.
        full_other, = self.stage(
            "postgres", "--archive", "other",
            PACKAGES=packages, ORDER_UP_TIER="full",
            ORDER_UP_ARTIFACT_IN=str(archive),
        )
        self.assertIn("package(buzz-admin) | package(buzz-search)", full_other[-1])
        self.assertNotIn("--locked", full_other)

        # Missing archive fails fast when packages are affected.
        self.stage("postgres", "--archive", "buzz-db", status=1,
                   PACKAGES=packages, ORDER_UP_ARTIFACT_IN=str(self.root / "missing.tar.zst"))

    def test_local_services_refuse_shared_namespaces(self):
        for pid, interfaces in ((2, [(1, "lo")]), (1, [(1, "lo"), (2, "eth0")])):
            with self.subTest(pid=pid, interfaces=interfaces), \
                    patch("os.getpid", return_value=pid), \
                    patch("socket.if_nameindex", return_value=interfaces), \
                    patch("subprocess.run") as run:
                with self.assertRaisesRegex(RuntimeError, "fresh PID and network"):
                    local_services.main("postgres")
                run.assert_not_called()

    def test_local_archive_without_nix_stops_before_using_host_clients(self):
        archive = self.root / "archive.tar.zst"
        archive.touch()
        clients = self.root / "clients"
        clients.mkdir()
        for tool in ("bash", "sh", "dirname", "mktemp", "rm"):
            (clients / tool).symlink_to(shutil.which(tool))
        for tool in ("cargo", "tar", "psql", "pg_isready", "redis-cli", "dropdb"):
            self.stub(f"clients/{tool}", f"""#!/bin/sh
echo '["{tool}"]' >> commands
exit 42""")
        for stage, args in (("postgres", ["buzz-db"]), ("integration-full", [])):
            with self.subTest(stage=stage):
                calls = self.stage(stage, "--archive", *args, status=1, path_override=str(clients),
                                   stderr_contains="require Nix", KITCHEN_BASE="base",
                                   PACKAGES="buzz-db", ORDER_UP_ARTIFACT_IN=str(archive))
                self.assertEqual(calls, [])

    def test_postgres_waits_for_connections_even_when_port_is_open(self):
        process = Mock()
        process.poll.return_value = None
        responses = [subprocess.CompletedProcess([], code) for code in (2, 1, 0)]
        with patch("subprocess.run", side_effect=responses) as probe, \
                patch("socket.create_connection") as connect, patch("time.sleep"):
            local_services.wait_for_service(process, "postgres", 5432)
            connect.assert_not_called()
            self.assertEqual(probe.call_count, 3)
            probe.assert_called_with(["pg_isready", "-q", "-d", "postgres", "-t", "1"])

    def test_postgres_rejecting_connections_times_out(self):
        process = Mock()
        process.poll.return_value = None
        with patch("time.monotonic", side_effect=[0, 1, 31]), patch("time.sleep"), \
                patch("subprocess.run", return_value=subprocess.CompletedProcess([], 1)):
            with self.assertRaisesRegex(TimeoutError, "postgres"):
                local_services.wait_for_service(process, "postgres", 5432)

    def test_local_archive_provisions_services_only_for_selected_stages(self):
        archive = self.root / "archive with spaces.tar.zst"
        archive.touch()
        env = dict(KITCHEN_BASE="base", ORDER_UP_ARTIFACT_IN=str(archive), PACKAGES="buzz-db")
        self.stub("nix", '#!/bin/sh\nexec cargo nix "$@"')
        postgres, = self.stage("postgres", "--archive", "buzz-db", **env)
        self.assertIn("nixpkgs#postgresql_17", postgres)
        self.assertIn("nixpkgs#pgschema", postgres)
        self.assertIn("nixpkgs#valkey", postgres)
        self.assertNotIn("nixpkgs#silo", postgres)
        self.assertEqual(postgres[-4:], ["postgres", "--archive-file", str(archive), "buzz-db"])
        integration, = self.stage("integration-full", "--archive", **env)
        self.assertIn("nixpkgs#silo", integration)
        self.assertIn("nixpkgs#minio-client", integration)
        self.assertEqual(integration[-3:], ["integration-full", "--archive-file", str(archive)])
        for command in (postgres, integration):
            for flag in ("--net", "--pid", "--kill-child"):
                self.assertIn(flag, command)
        for supplied in (dict(PGHOST="127.0.0.1"), dict(KUBERNETES_SERVICE_HOST="cluster")):
            call, = self.stage("postgres", "--archive", "buzz-db", **env, **supplied)
            self.assertEqual(call[0], "wrapper")
        self.assertEqual(self.stage("postgres", "--archive", "buzz-db", **env,
                                    ORDER_UP_TIER="scoped", ORDER_UP_PACKAGES="buzz-acp"), [])
        self.stage("postgres", "--archive", "buzz-db", **env, FAIL_CARGO="9", status=9)

    def test_build_archive_full_scoped_and_mold(self):
        # Record RUSTFLAGS along with cargo argv.
        self.stub("cargo", """#!/usr/bin/env python3
import json, os, sys
with open('commands', 'a') as out:
    print(json.dumps({"argv": sys.argv[1:], "rustflags": os.environ.get("RUSTFLAGS", "")}), file=out)
""")
        self.stub("mold", "#!/bin/sh\nexit 0")
        out_path = str(self.root / "out/nextest-ci.tar.zst")

        # Full build compiles helper binaries, archives the workspace and batches doctests.
        full = self.stage("build-archive", "full", ORDER_UP_ARTIFACT_OUT=out_path)
        self.assertEqual(len(full), 3)
        self.assertEqual(full[0]["argv"][:4], ["build", "--locked", "--profile", "ci"])
        self.assertIn("buzz-relay", full[0]["argv"])
        self.assertIn("buzz-cli", full[0]["argv"])
        self.assertIn("git-credential-nostr", full[0]["argv"])
        self.assertEqual(full[1]["argv"][:5], ["nextest", "archive", "--locked", "--cargo-profile", "ci"])
        self.assertIn("--workspace", full[1]["argv"])
        self.assertIn(out_path, full[1]["argv"])
        self.assertIn("-fuse-ld=mold", full[1]["rustflags"])
        self.assertEqual(full[2]["argv"], ["test", "--locked", "-p", "buzz-auth", "-p", "buzz-db",
                                           "-p", "buzz-acp", "-p", "buzz-backend-kubernetes",
                                           "-p", "buzz-sdk", "--doc"])

        # Scoped leaf PR skips helper binaries and archives only requested packages + matching doctests.
        scoped = self.stage(
            "build-archive", "order-up",
            ORDER_UP_TIER="scoped",
            ORDER_UP_PACKAGES="buzz-core buzz-auth",
            ORDER_UP_ARTIFACT_OUT=out_path,
        )
        self.assertEqual(len(scoped), 2)
        self.assertEqual(scoped[0]["argv"][:2], ["nextest", "archive"])
        self.assertIn("--package=buzz-core", scoped[0]["argv"])
        self.assertIn("--package=buzz-auth", scoped[0]["argv"])
        self.assertNotIn("--workspace", scoped[0]["argv"])
        self.assertEqual(scoped[1]["argv"], ["test", "--locked", "-p", "buzz-auth", "--doc"])

        # Scoped PR touching buzz-cli builds helper binaries and includes buzz-relay + buzz-test-client.
        cli_scoped = self.stage(
            "build-archive", "order-up",
            ORDER_UP_TIER="pr",
            ORDER_UP_PACKAGES="buzz-cli",
            ORDER_UP_ARTIFACT_OUT=out_path,
        )
        self.assertEqual(len(cli_scoped), 2)
        self.assertEqual(cli_scoped[0]["argv"][0], "build")
        self.assertIn("--package=buzz-cli", cli_scoped[1]["argv"])
        self.assertIn("--package=buzz-relay", cli_scoped[1]["argv"])
        self.assertIn("--package=buzz-test-client", cli_scoped[1]["argv"])

        # BUZZ_DISABLE_MOLD=1 suppresses mold injection.
        no_mold = self.stage(
            "build-archive", "order-up",
            ORDER_UP_TIER="scoped",
            ORDER_UP_PACKAGES="buzz-core",
            BUZZ_DISABLE_MOLD="1",
            ORDER_UP_ARTIFACT_OUT=out_path,
        )
        self.assertNotIn("mold", no_mold[0]["rustflags"])

    def test_integration_build_and_run_agree(self):
        db, e2e, tools = self.stage("integration", "build")
        self.assertIn("buzz-relay", db)
        self.assertIn("buzz-cli", tools)
        built = {arg.split("=", 1)[1] for arg in e2e if arg.startswith("--test=")}
        self.assertEqual(len(built), 21)
        for mode in ["git", "attachments", "quota", "replay", "workflow"]:
            call, = self.stage("integration", mode)
            self.assertIn("target/ci/postgres-test-binaries.json", call)
        scheduler, = self.stage("integration", "scheduler")
        relay, = self.stage("integration", "relay")
        early, late = [set(re.findall(r"binary\(=(\w+)\)", c[-1])) for c in (scheduler, relay)]
        self.assertEqual(len(early), 3)
        self.assertFalse(early & late)
        self.assertEqual(early | late, built)
        self.assertIn("--no-fail-fast", relay)
        self.assertIn("binary(=e2e_relay) &", relay[-1])
        self.assertEqual(relay[-1].count("test("), 10)

    def test_integration_full_archive_and_no_docker(self):
        # Scoped PR touching an unrelated crate exits 0 with no commands run.
        self.assertEqual(
            self.stage("integration-full", "--archive",
                       ORDER_UP_TIER="scoped",
                       ORDER_UP_PACKAGES="buzz-sandbox-reaper"),
            [],
        )

        # Create a real .tar.zst-like archive stub handled by a stubbed tar that populates extract_dir.
        archive = self.root / "in/nextest-ci.tar.zst"
        archive.parent.mkdir(parents=True, exist_ok=True)
        archive.write_bytes(b"archive-bytes")
        (self.root / "scripts/reconcile-schema-after-pgschema.sql").write_text("-- reconcile\n")
        (self.root / "schema").mkdir(exist_ok=True)
        (self.root / "schema/schema.sql").write_text("-- schema\n")

        # Build a clean bin dir WITHOUT cargo and WITHOUT docker.
        clean = self.root / "clean-bin"
        clean.mkdir()
        (clean / "python3").symlink_to(sys.executable)
        for tool in ("bash", "sh", "dirname", "mktemp", "rm", "cat", "sleep", "kill", "seq", "tail", "mkdir", "env"):
            found = shutil.which(tool)
            if found:
                (clean / tool).symlink_to(found)

        def clean_stub(name, body):
            p = clean / name
            p.write_text(body + "\n")
            p.chmod(0o755)

        log_path = str(self.log)
        clean_stub("tar", f"""#!/usr/bin/env python3
import json, os, pathlib, sys
with open({log_path!r}, 'a') as out:
    print(json.dumps(['tar', *sys.argv[1:]]), file=out)
dest = pathlib.Path(sys.argv[sys.argv.index('-C') + 1])
(dest / 'target/nextest').mkdir(parents=True, exist_ok=True)
(dest / 'target/nextest/binaries-metadata.json').write_text('{{}}')
(dest / 'target/nextest/cargo-metadata.json').write_text('{{}}')
(dest / 'target/ci').mkdir(parents=True, exist_ok=True)
for b in ('buzz-relay', 'buzz', 'git-credential-nostr'):
    bp = dest / 'target/ci' / b
    bp.write_text('#!/bin/sh\\nsleep 30\\n')
    bp.chmod(0o755)
""")
        clean_stub("cargo-nextest", f"""#!/usr/bin/env python3
import json, sys
with open({log_path!r}, 'a') as out:
    print(json.dumps(['cargo-nextest', *sys.argv[1:]]), file=out)
""")
        clean_stub("pg_isready", "#!/bin/sh\nexit 0")
        clean_stub("redis-cli", f"""#!/usr/bin/env python3
import json, sys
with open({log_path!r}, 'a') as out:
    print(json.dumps(['redis-cli', *sys.argv[1:]]), file=out)
print('PONG')
""")
        clean_stub("curl", """#!/usr/bin/env python3
import sys
if any('_readiness' in a for a in sys.argv):
    sys.stdout.write('200')
""")
        clean_stub("pgschema", f"""#!/usr/bin/env python3
import json, sys
with open({log_path!r}, 'a') as out:
    print(json.dumps(['pgschema', *sys.argv[1:]]), file=out)
""")
        clean_stub("psql", f"""#!/usr/bin/env python3
import json, sys
with open({log_path!r}, 'a') as out:
    print(json.dumps(['psql', *sys.argv[1:]]), file=out)
""")
        clean_stub("openssl", "#!/bin/sh\necho 0000000000000000000000000000000000000000000000000000000000000001")
        clean_stub("docker", "#!/bin/sh\necho 'docker must not be called' >&2\nexit 99")
        self.stub("scripts/start-relay-for-tests.sh", f"""#!/usr/bin/env python3
import json, os, pathlib, sys
run_dir = pathlib.Path(os.environ['BUZZ_RELAY_RUN_DIR'])
assert (run_dir / 'buzz-relay-scheduler.log').is_file()
assert not (run_dir / 'buzz-relay.pid').exists()
with open({log_path!r}, 'a') as out:
    print(json.dumps(['relay-dir', str(run_dir)]), file=out)
    print(json.dumps(['start-relay', os.environ.get('BUZZ_EXTERNAL_SERVICES', ''), *sys.argv[1:]]), file=out)
""")

        shared_log = self.root / "buzz-relay-scheduler.log"
        shared_log.write_text("another run")
        calls = self.stage(
            "integration-full", "--archive",
            path_override=str(clean),
            ORDER_UP_ARTIFACT_IN=str(archive),
            TMPDIR=str(self.root),
        )
        run_dir, = [Path(c[1]) for c in calls if c[0] == "relay-dir"]
        self.assertEqual(run_dir.parent, self.root)
        self.assertFalse(run_dir.exists())
        self.assertEqual(shared_log.read_text(), "another run")
        tools_called = [c[0] for c in calls]
        self.assertIn("tar", tools_called)
        self.assertIn("pgschema", tools_called)
        self.assertIn("psql", tools_called)
        self.assertIn("start-relay", tools_called)
        self.assertNotIn("docker", tools_called)
        self.assertEqual(tools_called.count("cargo-nextest"), 7)
        self.assertTrue(any(c == ["redis-cli", "-h", "127.0.0.1", "-p", "6379", "FLUSHALL"] for c in calls))
        self.assertTrue(any(c == ["start-relay", "1", "--no-build"] for c in calls))
        nextest_calls = [c for c in calls if c[0] == "cargo-nextest"]
        for c in nextest_calls:
            self.assertEqual(c[:3], ["cargo-nextest", "nextest", "run"])
            self.assertIn("--target-dir-remap", c)
            self.assertIn("--workspace-remap", c)

    def test_helm_full_sequence(self):
        chart = self.root / "deploy/charts/buzz"
        (chart / "ci").mkdir(parents=True)
        (chart / "tests/fixtures").mkdir(parents=True)
        (chart / "examples").mkdir(parents=True)
        (chart / "ci/eval-values.yaml").write_text("{}\n")
        (chart / "tests/fixtures/prod-values.yaml").write_text("{}\n")
        (chart / "examples/min-values.yaml").write_text("{}\n")

        log_path = str(self.log)
        for cmd in ("helm", "ct"):
            self.stub(cmd, f"""#!/usr/bin/env python3
import json, sys
with open({log_path!r}, 'a') as out:
    print(json.dumps([{cmd!r}, *sys.argv[1:]]), file=out)
""")
        self.stub("scripts/test-chart-packaging.sh", f"""#!/usr/bin/env python3
import json, sys
with open({log_path!r}, 'a') as out:
    print(json.dumps(['test-chart-packaging', *sys.argv[1:]]), file=out)
""")

        calls = self.stage("helm-full", "deploy/charts/buzz")
        self.assertEqual(calls[0], ["helm", "dependency", "build", "deploy/charts/buzz"])
        self.assertEqual(calls[1], ["test-chart-packaging", "deploy/charts/buzz"])
        self.assertEqual(calls[2], ["ct", "lint", "--config", "ct.yaml", "--all"])
        self.assertEqual(calls[3], ["helm", "unittest", "deploy/charts/buzz"])
        template_calls = calls[4:]
        self.assertEqual(len(template_calls), 3)
        rendered_files = {c[-1] for c in template_calls}
        self.assertEqual(rendered_files, {
            "deploy/charts/buzz/ci/eval-values.yaml",
            "deploy/charts/buzz/tests/fixtures/prod-values.yaml",
            "deploy/charts/buzz/examples/min-values.yaml",
        })


if __name__ == "__main__":
    unittest.main()

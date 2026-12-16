"""Check runner contracts without a Rust build or access to a database."""
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import tomllib
import unittest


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
        path.write_text(contents + "\n")
        path.chmod(0o755)

    def stage(self, script, mode, status=0, **env):
        self.log.write_text("")
        result = subprocess.run(
            ["bash", f"scripts/ci/{script}.sh", mode], cwd=self.root,
            env={"PATH": f"{self.root}:{os.environ['PATH']}", **env},
            text=True, capture_output=True,
        )
        self.assertEqual(result.returncode, status, result.stderr)
        return [json.loads(line) for line in self.log.read_text().splitlines()]

    def test_scoped_unit(self):
        calls = self.stage("unit", "order-up", ORDER_UP_TIER="quick",
                           ORDER_UP_PACKAGES="buzz-core buzz-auth buzz-cli sprig")
        self.assertEqual(len(calls), 5)
        self.assertIn("--package=buzz-core", calls[0])
        self.assertIn("--package=buzz-auth", calls[0])
        self.assertIn("mesh_jwks_proxy", calls[1])
        self.assertIn("--doc", calls[2])
        self.assertIn("--package=buzz-cli", calls[3])
        self.assertIn("--no-tests=pass", calls[4])
        self.assertFalse(any("--no-tests=pass" in args for args in calls[:4]))

    def test_full_fallback_and_fail_fast(self):
        full = self.stage("unit", "full")
        self.assertEqual(sum(args[0] == "nextest" for args in full), 10)
        self.assertEqual(sum("--doc" in args for args in full), 2)
        self.assertTrue(all("--locked" in args for args in full))
        for tier, packages in [("pr", ""), ("scheduled", "buzz-core"),
                               ("scoped", "sprig buzz-relay"), ("quick", "unknown")]:
            self.assertEqual(self.stage("unit", "order-up", ORDER_UP_TIER=tier,
                                        ORDER_UP_PACKAGES=packages), full)
        self.assertEqual(self.stage("unit", "full", status=9, FAIL_CARGO="9"), full[:1])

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


if __name__ == "__main__":
    unittest.main()

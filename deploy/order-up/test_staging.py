import json
import sqlite3
import sys
import tempfile
import time
import unittest
from concurrent.futures import ThreadPoolExecutor
from types import SimpleNamespace
from unittest.mock import Mock
from uuid import uuid4

from staging import (AGENT, MANAGER, REPO, TARGETS, WORKFLOW, advance, initialize,
                     plan, prepare_pr, reconcile, scope, release_route, resume_release, report)

SHA = "1f902b79c7aca3446672f7561d7eb93b565f7005"
REQUEST = dict(repository=REPO, environment="staging", sha=SHA, images=[AGENT, MANAGER])
OLD = "sha256:" + "0" * 64
OWNER = SimpleNamespace(kind="release-controller", owner="fixture-owner")


def fixture():
    snapshot = dict(**REQUEST, complete=True, main=SHA, manager_prerequisites=True,
                    safe_cutover=True, guard_installed=True, pins={}, ecr={}, runs=[])
    jobs = {}
    for i, (image, repo) in enumerate(TARGETS.items(), 1):
        value = "sha256:" + str(i) * 64
        snapshot["ecr"][image] = dict(immutable=True, tag="gk-" + SHA, digest=value)
        jobs[image] = dict(conclusion="success", digest=value, published=True)
        snapshot["pins"][image] = dict(repository=repo, current=value, running=value,
                                       healthy=True, exclusive_writer=True, failed=False,
                                       pr=dict(number=i, digest=value, previous=OLD,
                                               state="merged", gates_passed=True))
    snapshot["runs"].append(dict(sha=SHA, workflow=WORKFLOW, repository=REPO, id=1,
                                 ref="refs/heads/main", conclusion="success", jobs=jobs))
    snapshot["fresh_sandbox"] = snapshot["ecr"][AGENT]["digest"]
    return snapshot


def unpublished():
    snapshot = fixture()
    snapshot["runs"] = []
    for entry in snapshot["ecr"].values():
        entry["digest"] = None
    return snapshot


class Staging(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.path = tmp.name + "/ledger"
        self.db = sqlite3.connect(self.path)
        self.addCleanup(self.db.close)
        initialize(self.db)
        self.run_id = str(uuid4())
        with self.db:
            self.db.execute("INSERT INTO approvals VALUES(?,?,?,?,0)",
                            (self.run_id, OWNER.owner, scope(self.run_id, REQUEST), int(time.time())+600))

    def tick(self, snapshot, request=REQUEST, principal=OWNER):
        return reconcile(self.db, principal, self.run_id, request, lambda: snapshot)

    def test_approval(self):
        for principal in [SimpleNamespace(kind="job", owner=OWNER.owner),
                          SimpleNamespace(kind=OWNER.kind, owner="other")]:
            with self.assertRaises(PermissionError):
                self.tick(fixture(), principal=principal)
        for delta in [dict(sha="a"*40), dict(images=[AGENT]), dict(environment="production"),
                      dict(repository="other"), dict(sha="main"), dict(publish=True)]:
            with self.assertRaises((PermissionError, ValueError)):
                self.tick(fixture(), REQUEST | delta)
        for expires, revoked in [(0, 0), (2**40, 1)]:
            with self.db:
                self.db.execute("UPDATE approvals SET expires=?, revoked=?", (expires, revoked))
            with self.assertRaises(PermissionError):
                self.tick(fixture())

    def test_revoked_during_inventory(self):
        def observe():
            with self.db:
                self.db.execute("UPDATE approvals SET revoked=1")
            return unpublished()
        with self.assertRaises(PermissionError):
            reconcile(self.db, OWNER, self.run_id, REQUEST, observe)
        self.assertEqual(self.db.execute("SELECT count(*) FROM effects").fetchone()[0], 0)

    def test_failed_conclusion_and_prerequisites(self):
        data = fixture()
        data["runs"][0]["conclusion"] = "failure"
        self.assertEqual(self.tick(data)[0]["step"], "workflow failed")
        for delta in [dict(safe_cutover=False), dict(manager_prerequisites=False)]:
            result, action = self.tick(fixture() | delta)
            self.assertIsNone(action)
            self.assertEqual(result["verification"], "pending")

    def test_concurrency_and_timeout(self):
        def submit(_):
            db = sqlite3.connect(self.path)
            try:
                return reconcile(db, OWNER, self.run_id, REQUEST, unpublished)[1]
            finally:
                db.close()
        with ThreadPoolExecutor(2) as pool:
            self.assertEqual(sum(bool(action) for action in pool.map(submit, range(2))), 1)
        self.assertIsNone(self.tick(unpublished())[1])
        self.assertEqual(self.tick(fixture())[0]["step"], "complete")

    def test_main_and_provenance(self):
        for delta in [dict(main="f"*40), dict(guard_installed=False), dict(complete=False)]:
            self.assertIsNone(self.tick(unpublished() | delta)[1])
        for delta in [dict(sha="f"*40), dict(conclusion=None), dict(workflow="other")]:
            data = fixture()
            data["runs"][0].update(delta)
            self.assertEqual(self.tick(data)[0]["verification"], "pending")
        data = fixture()
        data["ecr"][MANAGER]["digest"] = OLD
        self.assertEqual(self.tick(data)[0]["step"], "provenance " + MANAGER)

    def test_partial(self):
        data = fixture()
        data["runs"][0]["conclusion"] = "failure"
        data["runs"][0]["jobs"][AGENT]["conclusion"] = "failure"
        data["ecr"][AGENT]["digest"] = None
        services = Mock()
        services.observe.return_value = data
        services.dispatch.side_effect = TimeoutError()
        result = advance(self.db, OWNER, self.run_id, REQUEST, services)
        self.assertIn("Unconfirmed", result["recovery"])
        advance(self.db, OWNER, self.run_id, REQUEST, services)
        services.dispatch.assert_called_once()
        inputs = services.dispatch.call_args.args[1]["inputs"]
        self.assertEqual(inputs["expected_sha"], SHA)
        self.assertEqual({k for k, v in inputs.items() if v is True}, {"buzz_agent", "publish"})

    def test_rollout(self):
        data = fixture()
        manager = data["pins"][MANAGER]
        manager["failed"] = True
        status, action = self.tick(data)
        self.assertIsNone(action)
        self.assertEqual(status["deployment"], "failed")
        self.assertEqual(status["rollback"][MANAGER], OLD)
        self.assertEqual(self.tick(fixture())[0]["deployment"], "failed")

    def test_failure_precedes_other_work(self):
        data = unpublished()
        data["pins"][MANAGER]["failed"] = True
        status, action = plan(REQUEST, data)
        self.assertIsNone(action)
        self.assertEqual(status["deployment"], "failed")
        data = fixture()
        data["pins"][MANAGER]["healthy"] = False
        data["pins"][AGENT]["failed"] = True
        status, action = self.tick(data)
        self.assertIsNone(action)
        self.assertEqual(status["rollback"], {MANAGER: OLD, AGENT: OLD})
        self.assertEqual(self.tick(fixture())[0]["deployment"], "failed")

    def test_agent_only_checks_manager(self):
        data = fixture()
        data["pins"][MANAGER]["exclusive_writer"] = False
        for change in [{}, dict(current=OLD, pr=None)]:
            data["pins"][AGENT].update(change)
            status, action = plan(REQUEST | dict(images=[AGENT]), data)
            self.assertIsNone(action)
            self.assertEqual(status["step"], "manager ownership")

    def test_reserved_until_completion_and_replay(self):
        other = str(uuid4())
        with self.db:
            self.db.execute("INSERT INTO approvals VALUES(?,?,?,?,0)",
                            (other, OWNER.owner, scope(other, REQUEST), int(time.time()) + 600))
        data = fixture()
        data["pins"][MANAGER]["pr"]["state"] = "open"
        self.assertEqual(self.tick(data)[0]["step"], "PR gates " + MANAGER)
        with self.assertRaises(RuntimeError):
            reconcile(self.db, OWNER, other, REQUEST, unpublished)
        result, _ = self.tick(fixture())
        self.assertEqual(result["step"], "complete")
        self.assertIsNotNone(reconcile(self.db, OWNER, other, REQUEST, unpublished)[1])
        self.assertEqual(self.tick(unpublished()), (result, None))

    def test_claimed_pin_requires_gated_pr(self):
        data = fixture()
        pin = data["pins"][MANAGER]
        pin.update(current=OLD, pr=None)
        self.assertIsNotNone(self.tick(data)[1])
        pin["pr"] = fixture()["pins"][MANAGER]["pr"] | dict(state="open")
        waiting, _ = self.tick(data)
        pin.update(current=pin["running"], pr=None)
        missing, action = self.tick(data)
        self.assertIsNone(action)
        self.assertEqual(missing["step"], "PR gates " + MANAGER)
        self.assertEqual(missing["rollback"][MANAGER], OLD)
        self.assertTrue(waiting["prs"])
        self.assertEqual(missing["prs"], waiting["prs"])
        self.assertEqual(self.tick(fixture())[0]["step"], "complete")

    def test_gates(self):
        data = fixture()
        manager = data["pins"][MANAGER]
        manager.update(failed=False, exclusive_writer=False)
        self.assertEqual(self.tick(data)[0]["step"], "manager ownership")
        manager.update(exclusive_writer=True)
        manager["pr"]["gates_passed"] = False
        self.assertEqual(self.tick(data)[0]["step"], "PR gates " + MANAGER)
        manager["pr"]["gates_passed"] = True
        data["fresh_sandbox"] = OLD
        self.assertEqual(self.tick(data)[0]["step"], "fresh sandbox")

    def test_delayed_observation(self):
        old = fixture()
        old["pins"][AGENT].update(current=OLD, pr=None)
        failed = fixture()
        failed["pins"][MANAGER]["failed"] = True
        services = Mock()

        def delayed():
            other = sqlite3.connect(self.path)
            try:
                reconcile(other, OWNER, self.run_id, REQUEST, lambda: failed)
            finally:
                other.close()
            return old

        services.observe.side_effect = delayed
        result = advance(self.db, OWNER, self.run_id, REQUEST, services)
        self.assertEqual(result["step"], "superseded")
        services.open_draft.assert_not_called()
        self.assertEqual(self.tick(old)[0]["deployment"], "failed")
        self.assertEqual(self.db.execute("SELECT count(*) FROM effects").fetchone()[0], 0)

    def test_mixed_attempts(self):
        data = fixture()
        run = data["runs"][0]
        job = run["jobs"].pop(AGENT)
        data["runs"].append(run | dict(id=2, conclusion="failure", jobs={AGENT: job}))
        self.assertEqual(self.tick(data)[0]["step"], "workflow failed")
        run["jobs"][AGENT] = job | dict(digest=OLD)
        self.assertEqual(self.tick(data)[0]["step"], "workflow failed")

    def test_preparation_retry(self):
        data = fixture()
        data["pins"][MANAGER].update(current=OLD, pr=None)
        services = Mock()
        services.observe.return_value = data
        valid = ("pin " + OLD, "pin {digest}", SHA)
        services.read_staging_pin.side_effect = [TimeoutError(), ("stale", *valid[1:]), valid, valid]
        services.open_draft.side_effect = TimeoutError()
        for _ in range(2):
            result = advance(self.db, OWNER, self.run_id, REQUEST, services)
            self.assertEqual(result["step"], "pin preparation " + MANAGER)
            self.assertEqual(report(self.db, self.run_id), result)
            services.open_draft.assert_not_called()
        result = advance(self.db, OWNER, self.run_id, REQUEST, services)
        self.assertIn("Unconfirmed", result["recovery"])
        advance(self.db, OWNER, self.run_id, REQUEST, services)
        services.open_draft.assert_called_once()

    def test_route(self):
        run = str(uuid4())
        path = "/api/v1/releases/ghost-kitchen/staging/" + run
        controller = Mock()
        buzz = ("buzz", "agent", "thread", "event")
        paseo = ("paseo", "agent", "conversation", "request")

        def authenticate(token, *_):
            if token == "job":
                return SimpleNamespace(kind="job")
            origin = paseo if token == "paseo" else buzz
            if token == "other":
                origin = ("buzz", "other", "thread", "event")
            return SimpleNamespace(**vars(OWNER), origin=origin, direct=token != "forward",
                                   author="other" if token == "spoof" else OWNER.owner)

        controller.authenticate.side_effect = authenticate
        approval = SimpleNamespace(run=run, owner=OWNER.owner, request=REQUEST,
                                   origins=[buzz, paseo], expires=int(time.time())+600, revoked=False)
        controller.verified_approval.return_value = approval
        services = controller.services.return_value
        services.observe.side_effect = [unpublished(), unpublished(), fixture()]
        for token in ("job", "forward", "other", "spoof"):
            with self.assertRaises(PermissionError):
                release_route(self.db, "POST", path, REQUEST, token, controller)
        services.observe.assert_not_called()
        for token in ("buzz", "paseo"):
            status = release_route(self.db, "POST", path, REQUEST, token, controller)
            self.assertEqual(status["step"], "publish")
            self.assertEqual(release_route(self.db, "GET", path, None, token, controller), status)
        status = resume_release(self.db, run, controller)
        self.assertEqual(status["step"], "complete")
        self.assertEqual(release_route(self.db, "POST", path, REQUEST, "buzz", controller), status)
        services.dispatch.assert_called_once()
        approval.run = str(uuid4())
        with self.assertRaises(PermissionError):
            release_route(self.db, "POST", path.replace(run, approval.run), REQUEST, "buzz", controller)
        approval.run = run
        approval.revoked = True
        with self.assertRaises(PermissionError):
            release_route(self.db, "POST", path, REQUEST, "fixture", controller)

    def test_revoked_origin_on_resume_and_delivery(self):
        origin = ("buzz", "agent", "thread", "event")
        run = self.run_id
        controller = Mock()
        controller.authenticate.return_value = SimpleNamespace(
            **vars(OWNER), origin=origin, direct=True, author=OWNER.owner)
        approved = SimpleNamespace(run=run, owner=OWNER.owner, request=REQUEST, origins=[origin],
                                   expires=int(time.time()) + 300, revoked=False)
        controller.verified_approval.return_value = approved
        services = controller.services.return_value
        services.observe.return_value = unpublished() | dict(guard_installed=False)
        release_route(self.db, "POST", "/api/v1/releases/ghost-kitchen/staging/" + run,
                      REQUEST, "buzz", controller)
        approved.origins.clear()
        with self.assertRaises(PermissionError):
            resume_release(self.db, run, controller)
        approved.origins.append(origin)

        def revoke_during_inventory():
            approved.origins.clear()
            return unpublished()

        services.observe.side_effect = revoke_during_inventory
        resume_release(self.db, run, controller)
        services.dispatch.assert_not_called()

    def test_pins(self):
        data = fixture()
        for pin in data["pins"].values():
            pin.update(current=OLD, pr=None)
        for image in [MANAGER, AGENT]:
            _, action = self.tick(data)
            self.assertEqual(action["image"], image)
            self.assertIsNone(self.tick(data)[1])
            line = "staging = " + OLD + "\n"
            selector = "staging = {digest}"
            draft = prepare_pr(action, line+"other\n", selector)
            self.assertEqual(draft["content"], line.replace(OLD, action["digest"])+"other\n")
            with self.assertRaises(ValueError):
                prepare_pr(action, line*2, selector)
            data["pins"][image] = fixture()["pins"][image]
        self.assertEqual(self.tick(data)[0]["verification"], "verified")


if __name__ == "__main__":
    if sys.argv[1:] == ["--dry-run"]:
        print(json.dumps(dict(fixture=True, request=REQUEST,
                              result=plan(REQUEST, unpublished() | {
                                  "main": "119abf6c7da9c7ad8cba898a4ac12c3172776add",
                                  "guard_installed": False}))))
    else:
        unittest.main()

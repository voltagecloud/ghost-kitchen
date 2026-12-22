import hashlib
import json
import time
import unittest
from dataclasses import replace
from unittest.mock import patch
from uuid import uuid4

from coincurve import PrivateKey

import buzz_staging as buzz

SHA = "a" * 40
START = "Brokkr, deploy Ghost Kitchen to staging"
EXACT = START + " " + SHA + " buzz-sandbox-reaper buzz-agent"
STATUS = "Brokkr, staging status"
LINK = "https://github.com/voltagecloud/ghost-kitchen/actions/runs/42"


class Fixture(unittest.TestCase):
    def setUp(self):
        self.key = PrivateKey()
        self.auth = buzz.Access(self.key.public_key_xonly.format().hex(),
                                PrivateKey().public_key_xonly.format().hex(),
                                str(uuid4()), "Brokkr", True, True, True)
        self.events, self.runs, self.threads = {}, {}, {}
        self.seen, self.effects = set(), set()
        self.calls, self.messages = [], []

    def sign(self, content, root=None, extra=None, age=0, key=None):
        key = key or self.key
        tags = [["h", self.auth.channel], ["p", self.auth.agent]]
        if root:
            tags.append(["e", root, "", "reply"])
        tags.extend(extra or [])
        fields = [key.public_key_xonly.format().hex(), int(time.time()) - age, 9, tags, content]
        digest = hashlib.sha256(json.dumps([0, *fields], separators=(",", ":")).encode()).digest()
        event = dict(zip(("pubkey", "created_at", "kind", "tags", "content"), fields))
        event.update(id=digest.hex(), sig=key.sign_schnorr(digest).hex())
        self.events[event["id"]] = event
        return event["id"]

    def accepted(self, event):
        return self.events[event]

    def access(self, origin):
        return self.auth

    def claim(self, origin):
        if origin.event in self.seen:
            return False
        self.seen.add(origin.event)
        return True

    def resolve(self, origin, scope):
        thread = (origin.owner, origin.agent, origin.channel, origin.root)
        if scope:
            key = origin.owner, json.dumps(scope, sort_keys=True)
            self.threads[thread] = key
            self.runs.setdefault(key, buzz.Release(str(uuid4()), origin.owner, scope,
                                                   int(time.time()) + 600, "pending"))
        return self.runs[self.threads[thread]]

    def request(self, origin, method, path, body):
        release = self.resolve(origin, None)
        self.calls.append((method, path, body))
        if method == "POST":
            self.effects.add(release.run)
        return dict(run=release.run, approver=origin.owner, workflows=[LINK], prs=[],
                    step="workflow running" if body else "complete", publication="verified",
                    deployment="pending" if body else "healthy",
                    verification="pending" if body else "verified",
                    recovery="Wait for completion" if body else None)

    def reply_private(self, origin, message):
        self.messages.append((origin.root, message))

    def test_conversation(self):
        root = self.sign(START + ".")
        self.assertTrue(buzz.handle(self, root))
        self.assertEqual(self.messages[-1], (root, buzz.HELP))
        self.assertFalse(self.runs)
        buzz.handle(self, self.sign(EXACT, root))
        key, release = next(iter(self.runs.items()))
        for field in (buzz.REPO, SHA, "buzz-agent", "buzz-sandbox-reaper", "staging", release.run):
            self.assertIn(field, self.messages[-1][1])
        buzz.handle(self, self.sign("Brokkr, approved", root))
        self.assertFalse(self.calls)
        self.runs[key] = replace(release, decision="approved")
        event = self.sign(EXACT, root, age=2)
        self.assertTrue(buzz.handle(self, event))
        self.assertFalse(buzz.handle(self, event))
        self.assertEqual(self.calls, [("POST", buzz.PATH + release.run, release.scope)])
        self.assertIn(LINK, self.messages[-1][1])
        self.assertIn("Wait for completion", self.messages[-1][1])
        buzz.handle(self, self.sign(STATUS, root))
        self.assertEqual(self.calls[-1], ("GET", buzz.PATH + release.run, None))
        self.assertIn("verification verified", self.messages[-1][1])
        self.assertEqual({r for r, _ in self.messages}, {root})

    def test_paseo_first(self):
        scope = buzz.parse_scope(EXACT.split(", ")[1])
        run = str(uuid4())
        self.runs[self.auth.owner, json.dumps(scope, sort_keys=True)] = buzz.Release(
            run, self.auth.owner, scope, int(time.time()) + 300, "approved")
        self.effects.add(run)
        buzz.handle(self, self.sign(EXACT))
        self.assertEqual(self.calls, [("POST", buzz.PATH + run, scope)])
        self.assertEqual(self.effects, {run})

    def test_reject(self):
        root = self.sign(EXACT)
        bad = self.sign(EXACT, age=5)
        self.events[bad]["sig"] = "00" * 64
        for event in (bad, self.sign(EXACT, age=301), self.sign(EXACT, key=PrivateKey()),
                      self.sign(EXACT, extra=[["q", root]]), self.sign(EXACT, extra=[["p", "x"]]),
                      self.sign("Forwarded: " + EXACT), self.sign(EXACT.replace("staging", "production")),
                      self.sign(EXACT, self.sign(START, key=PrivateKey()))):
            self.assertFalse(buzz.handle(self, event))
        auth = self.auth
        for change in (dict(owner="other"), dict(agent="other"), dict(channel="other"),
                       dict(private=False), dict(eligible=False), dict(authenticated_human=False)):
            self.auth = replace(auth, **change)
            self.assertFalse(buzz.handle(self, root))
        self.assertFalse(self.messages or self.calls or self.runs)

    @patch("time.time", return_value=1797940800)  # 2026-12-22T12:00:00Z
    def test_investigation_cannot_reuse_staging_approval(self, _clock):
        root = self.sign(EXACT)
        self.assertTrue(buzz.handle(self, root))
        key, release = next(iter(self.runs.items()))
        self.runs[key] = replace(release, decision="approved")
        private = self.auth
        for request in ("Read inventory", "Read metrics", "Read inventory and metrics for seven days",
                        "Restart payments-example", "Rollback payments", "Close 9007199254740993",
                        "Approved. " + EXACT):
            content = "Brokkr, " + request
            self.assertFalse(buzz.handle(self, self.sign(content)))
            event = self.sign(content, root)
            self.auth = replace(private, private=False)
            before = len(self.messages)
            self.assertFalse(buzz.handle(self, event))
            self.assertEqual(len(self.messages), before)
            self.auth = private
            self.assertTrue(buzz.handle(self, event))
            self.assertEqual(self.messages[-1], (
                root, "Nothing changed. Execution is unavailable for this request. "
                "For a read-only review, return to an authorized private session."))
            self.assertFalse(buzz.handle(self, event))
        self.assertFalse(self.calls or self.effects)
        self.assertEqual(len(self.runs), 1)

    def test_partial_and_isolation(self):
        buzz.handle(self, self.sign(EXACT))
        root = self.sign(START + " " + SHA)
        buzz.handle(self, root)
        self.assertEqual(self.messages[-1], (root, buzz.HELP))
        buzz.handle(self, self.sign(STATUS, root))
        self.assertEqual(self.messages[-1], (root, buzz.UNAVAILABLE))
        self.assertFalse(self.calls)

    def test_invalid_authority(self):
        root = self.sign(EXACT)
        buzz.handle(self, root)
        key, pending = next(iter(self.runs.items()))
        approved = replace(pending, decision="approved")
        for age, change in enumerate((dict(decision="revoked"), dict(expires=1),
                                      dict(owner="other"), dict(scope=dict(pending.scope, sha="b"*40)),
                                      dict(scope=dict(pending.scope, images=["buzz-agent"])))):
            self.runs[key] = replace(approved, **change)
            buzz.handle(self, self.sign(EXACT, root, age=age))
            self.assertEqual(self.messages[-1], (root, buzz.UNAVAILABLE))
        self.assertFalse(self.calls)
        self.runs[key] = approved
        self.request = None
        buzz.handle(self, self.sign(EXACT, root, age=10))
        self.assertEqual(self.messages[-1], (root, buzz.UNAVAILABLE))

    def test_shared_controller(self):
        import sqlite3
        from types import SimpleNamespace
        from unittest.mock import Mock

        import staging
        import test_staging

        db = sqlite3.connect(":memory:")
        self.addCleanup(db.close)
        staging.initialize(db)
        principal = SimpleNamespace(kind="release-controller", owner=self.auth.owner)
        services = Mock()
        services.observe.return_value = test_staging.unpublished()
        root = self.sign(EXACT.replace(SHA, test_staging.SHA))
        buzz.handle(self, root)
        key, release = next(iter(self.runs.items()))
        self.runs[key] = replace(release, decision="approved")
        with db:
            db.execute("INSERT INTO approvals VALUES(?,?,?,?,0)",
                       (release.run, principal.owner, staging.scope(release.run, release.scope),
                        release.expires))
        # Simulated Paseo submission against the actual reconciler.
        staging.advance(db, principal, release.run, test_staging.REQUEST, services)

        def submit(origin, method, path, body):
            self.calls.append((method, path))
            return staging.advance(db, principal, path.split("/")[-1], body, services)

        self.request = submit
        buzz.handle(self, self.sign(EXACT.replace(SHA, test_staging.SHA), root))
        self.assertEqual(self.calls, [("POST", buzz.PATH + release.run)])
        self.assertIn("Prior intent recorded", self.messages[-1][1])
        services.dispatch.assert_called_once()

    def test_controller_recovery_text(self):
        import sqlite3
        from types import SimpleNamespace
        from unittest.mock import Mock
        import staging
        import test_staging

        db = sqlite3.connect(":memory:")
        self.addCleanup(db.close)
        staging.initialize(db)
        run = str(uuid4())
        request = test_staging.REQUEST
        release = buzz.Release(run, self.auth.owner, request, int(time.time()) + 300, "approved")
        with db:
            db.execute("INSERT INTO approvals VALUES(?,?,?,?,0)",
                       (run, release.owner, staging.scope(run, request), release.expires))
        principal = SimpleNamespace(kind="release-controller", owner=release.owner)
        services = Mock()
        services.observe.side_effect = [test_staging.unpublished() | dict(guard_installed=False),
                                        TimeoutError()]
        for expected in ["Require reviewed expected_sha gate", "Refresh staging observations"]:
            status = staging.advance(db, principal, run, request, services)
            self.assertIn(expected, buzz.render(status, release))
        services.dispatch.assert_not_called()

    def test_progress_is_read_only(self):
        event = self.sign(EXACT, age=600)
        release = buzz.Release(str(uuid4()), self.auth.owner, buzz.parse_scope(EXACT.split(", ")[1]),
                               int(time.time()) + 300, "approved")
        self.submission_events = lambda run: [event]
        self.bound_release = lambda origin: release
        self.resolve = lambda origin, scope: release
        self.assertTrue(buzz.progress(self, release.run))
        self.assertEqual(self.calls, [("GET", buzz.PATH + release.run, None)])
        self.assertIn("verification verified", self.messages[-1][1])
        self.auth = replace(self.auth, eligible=False)
        self.assertFalse(buzz.progress(self, release.run))
        self.assertEqual(len(self.messages), 1)

    def test_reject_wrong_status_and_external_links(self):
        root = self.sign(EXACT)
        buzz.handle(self, root)
        key, pending = next(iter(self.runs.items()))
        self.runs[key] = replace(pending, decision="approved")
        request = self.request
        for age, change in enumerate((dict(run=str(uuid4())), dict(approver="other"),
                                      dict(prs=["https://example.invalid/other"]))):
            self.request = lambda *args: dict(request(*args), **change)
            buzz.handle(self, self.sign(STATUS, root, age=age))
            self.assertEqual(self.messages[-1], (root, buzz.UNAVAILABLE))

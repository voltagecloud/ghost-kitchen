import hashlib
import json
import sqlite3
import tempfile
import time
import unittest
from uuid import uuid4

from coincurve import PrivateKey

import buzz_staging as buzz
from buzz_bridge import Bridge, StagingRoute
from buzz_store import Store

SHA = "a" * 40
SCOPE = dict(repository=buzz.REPO, environment="staging", sha=SHA, images=["buzz-agent", "buzz-sandbox-reaper"])
EXACT = f"Brokkr, deploy Ghost Kitchen to staging {SHA} buzz-agent buzz-sandbox-reaper"
LINK = "https://github.com/voltagecloud/ghost-kitchen/actions/runs/42"


def pub(key):
    return key.public_key_xonly.format().hex()


class Relay:
    def __init__(self):
        self.events, self.local = {}, set()

    def get(self, event_id):
        return self.events.get(event_id)

    def delivered(self, event_id, agent):
        return (event_id, agent) in self.local


class Directory:
    def __init__(self):
        self.rows = {}

    def access(self, owner, agent, channel):
        return self.rows.get((owner, agent, channel))


class Sender:
    def __init__(self):
        self.sent = []

    def send(self, agent, channel, root, message):
        self.sent.append((agent, channel, root, message))


class Controller:
    """Stands in for the staging route: one effect per run, status read-only."""

    def __init__(self):
        self.calls, self.effects, self.fail = [], set(), False

    def submission_events(self, run):
        return {proof["request_event"] for proof, method, _, _ in self.calls
                if method == "POST" and proof["run"] == run}

    def call(self, proof, method, path, body):
        if self.fail:
            raise ConnectionError
        self.calls.append((proof, method, path, body))
        if method == "POST":
            self.effects.add(proof["run"])
        return dict(run=proof["run"], approver=proof["owner"], workflows=[LINK], prs=[],
                    step="workflow running", publication="pending", deployment="pending",
                    verification="pending", recovery=None)


class Base(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.db = sqlite3.connect(tmp.name + "/c.db", isolation_level=None, timeout=10)
        self.addCleanup(self.db.close)
        self.key = PrivateKey()
        self.owner, self.agent = pub(self.key), pub(PrivateKey())
        self.channel = str(uuid4())
        self.relay, self.directory, self.sender, self.ctl = Relay(), Directory(), Sender(), Controller()
        self.allow()
        self.bridge = Bridge(Store(self.db), self.relay, self.directory, self.sender, self.ctl)

    def allow(self, **kw):
        fields = dict(owner=self.owner, agent=self.agent, channel=self.channel, name="Brokkr",
                      authenticated_human=True, eligible=True, private=True)
        fields.update(kw)
        self.directory.rows[(self.owner, self.agent, self.channel)] = buzz.Access(**fields)

    def sign(self, content, root=None, key=None, local=True, agent=None, channel=None):
        key = key or self.key
        tags = [["h", channel or self.channel], ["p", agent or self.agent]]
        if root:
            tags.append(["e", root, "", "reply"])
        fields = [pub(key), int(time.time()), 9, tags, content]
        digest = hashlib.sha256(json.dumps([0, *fields], separators=(",", ":")).encode()).digest()
        event = dict(zip(("pubkey", "created_at", "kind", "tags", "content"), fields))
        event.update(id=digest.hex(), sig=key.sign_schnorr(digest).hex())
        self.relay.events[event["id"]] = event
        if local:
            self.relay.local.add((event["id"], agent or self.agent))
        return event["id"]

    def approve(self, run, **kw):
        row = dict(owner=self.owner, expires=int(time.time()) + 300, revoked=0)
        row.update(kw)
        self.db.execute("INSERT INTO approvals VALUES(?,?,?,?,?)",
                        (run, row["owner"], json.dumps(SCOPE, sort_keys=True), row["expires"], row["revoked"]))

    def pending(self):
        return self.db.execute("SELECT run FROM buzz_pending").fetchone()[0]


class Conversation(Base):
    def test_request_through_approval_to_status(self):
        root = self.sign(EXACT)
        self.assertTrue(buzz.handle(self.bridge, root))
        run = self.pending()
        self.assertIn("Approve run " + run, self.sender.sent[-1][3])
        self.assertEqual(self.ctl.calls, [])
        self.approve(run)
        self.assertTrue(buzz.handle(self.bridge, self.sign(EXACT, root)))
        self.assertEqual(self.ctl.effects, {run})
        proof, method, path, body = self.ctl.calls[-1]
        self.assertEqual((method, path, body), ("POST", buzz.PATH + run, SCOPE))
        self.assertEqual(proof, dict(entry="buzz", owner=self.owner, agent=self.agent, channel=self.channel,
                                     root=root, event=proof["event"], request_event=root, run=run))
        self.assertTrue(buzz.handle(self.bridge, self.sign("Brokkr, staging status", root)))
        self.assertEqual(self.ctl.calls[-1][1:], ("GET", buzz.PATH + run, None))
        # Every reply goes to the origin channel and thread root, as the agent.
        self.assertTrue(all(m[:3] == (self.agent, self.channel, root) for m in self.sender.sent))
        self.assertTrue(buzz.progress(self.bridge, run))
        self.assertEqual(self.ctl.calls[-1][1], "GET")
        self.assertEqual(self.ctl.effects, {run})

    def test_reply_recheck_after_revocation(self):
        root = self.sign(EXACT)
        buzz.handle(self.bridge, root)
        self.approve(self.pending())
        self.allow(eligible=False)
        before = len(self.sender.sent)
        self.assertFalse(buzz.handle(self.bridge, self.sign(EXACT, root)))
        self.assertEqual((len(self.sender.sent), self.ctl.calls), (before, []))

    def test_controller_failure_fails_closed_with_recovery_text(self):
        root = self.sign(EXACT)
        buzz.handle(self.bridge, root)
        self.approve(self.pending())
        self.ctl.fail = True
        self.assertTrue(buzz.handle(self.bridge, self.sign(EXACT, root)))
        self.assertEqual(self.sender.sent[-1][3], buzz.UNAVAILABLE)
        self.assertEqual(self.ctl.effects, set())


class Rejections(Base):
    def rejected(self, event):
        before = len(self.sender.sent)
        self.assertFalse(buzz.handle(self.bridge, event))
        self.assertEqual((len(self.sender.sent), self.ctl.calls), (before, []))

    def test_not_a_local_delivery(self):
        self.rejected(self.sign(EXACT, local=False))  # shared history or forwarded copy

    def test_unknown_event(self):
        self.assertFalse(buzz.handle(self.bridge, "f" * 64))

    def test_other_user_or_ineligible_agent(self):
        self.rejected(self.sign(EXACT, key=PrivateKey()))  # signer is not an owner
        self.allow(eligible=False)
        self.rejected(self.sign(EXACT))

    def test_access_mismatch_rejected(self):
        for kw in (dict(owner=pub(PrivateKey())), dict(authenticated_human=False), dict(private=False),
                   dict(agent=pub(PrivateKey()))):
            self.allow(**kw)
            with self.assertRaises(PermissionError):
                self.bridge.access(buzz.Origin(self.owner, self.agent, self.channel, "r" * 64, "e" * 64))
        self.allow()

    def test_wrong_channel_and_agent(self):
        self.rejected(self.sign(EXACT, channel=str(uuid4())))
        self.rejected(self.sign(EXACT, agent=pub(PrivateKey())))

    def test_replay_has_no_second_effect(self):
        root = self.sign(EXACT)
        buzz.handle(self.bridge, root)
        self.approve(self.pending())
        event = self.sign(EXACT, root)
        self.assertTrue(buzz.handle(self.bridge, event))
        calls = len(self.ctl.calls)
        self.assertFalse(buzz.handle(self.bridge, event))
        self.assertEqual(len(self.ctl.calls), calls)

    def test_thread_isolation_and_partial_scope(self):
        root = self.sign(EXACT)
        buzz.handle(self.bridge, root)
        self.approve(self.pending())
        # A different thread asking for one image does not inherit the wider approval.
        partial = self.sign(f"Brokkr, deploy Ghost Kitchen to staging {SHA} buzz-agent")
        self.assertTrue(buzz.handle(self.bridge, partial))
        self.assertIn("Approve run", self.sender.sent[-1][3])
        self.assertEqual(self.ctl.calls, [])
        # Status from a thread that never bound a run is refused.
        self.rejected(self.sign("Brokkr, staging status"))

    def test_revoked_and_expired_need_fresh_approval(self):
        root = self.sign(EXACT)
        buzz.handle(self.bridge, root)
        self.approve(self.pending(), revoked=1)
        self.assertTrue(buzz.handle(self.bridge, self.sign(EXACT, root)))
        self.assertIn("Approve run", self.sender.sent[-1][3])
        self.assertEqual(self.ctl.calls, [])


class DirectRequest(Base):
    """request() must refuse anything the bridge cannot tie to a claimed, approved, bound run."""

    def setUp(self):
        super().setUp()
        self.root = self.sign(EXACT)
        buzz.handle(self.bridge, self.root)
        self.run = self.pending()
        self.approve(self.run)
        self.origin = buzz.Origin(self.owner, self.agent, self.channel, self.root, self.root)

    def test_ok(self):
        self.bridge.request(self.origin, "POST", buzz.PATH + self.run, SCOPE)

    def test_refusals(self):
        self.relay.local.add(("9" * 64, self.agent))  # delivered, but never claimed
        other = buzz.Origin(self.owner, self.agent, self.channel, self.root, "9" * 64)
        cases = [
            (other, "POST", buzz.PATH + self.run, SCOPE),  # unclaimed event
            (self.origin, "DELETE", buzz.PATH + self.run, None),
            (self.origin, "POST", buzz.PATH + str(uuid4()), SCOPE),  # run is never caller-chosen
            (self.origin, "POST", buzz.PATH + self.run, dict(SCOPE, images=["buzz-agent"])),
            (self.origin, "POST", buzz.PATH + self.run, None),
            (self.origin, "GET", buzz.PATH + self.run, SCOPE),
        ]
        for case in cases:
            with self.assertRaises(PermissionError):
                self.bridge.request(*case)
        self.assertEqual(self.ctl.calls, [])

    def test_revoked_after_binding(self):
        self.db.execute("UPDATE approvals SET revoked=1")
        with self.assertRaises(PermissionError):
            self.bridge.request(self.origin, "GET", buzz.PATH + self.run, None)

    def test_reply_rechecks_access(self):
        self.allow(eligible=False)
        before = len(self.sender.sent)
        with self.assertRaises(PermissionError):
            self.bridge.reply_private(self.origin, "hello")
        self.assertEqual(len(self.sender.sent), before)

    def test_reply_limits(self):
        for bad in ("", "x" * 5000, None):
            with self.assertRaises(ValueError):
                self.bridge.reply_private(self.origin, bad)

    def test_status_event_cannot_submit(self):
        event = self.sign("Brokkr, staging status", self.root)
        self.assertTrue(buzz.handle(self.bridge, event))
        origin = buzz.verify(self.relay.get(event), event)
        with self.assertRaises(PermissionError):
            self.bridge.request(origin, "POST", buzz.PATH + self.run, SCOPE)


class SharedRoute(Base):
    def test_verified_origins_share_one_operation(self):
        self.exercise_route(paseo_first=True)

    def test_direct_approval_before_any_submission(self):
        self.exercise_route(paseo_first=False)

    def exercise_route(self, paseo_first):
        import staging
        import test_staging
        from types import SimpleNamespace
        from unittest.mock import Mock

        db = sqlite3.connect(self.db.execute("PRAGMA database_list").fetchone()[2])
        self.addCleanup(db.close)
        staging.initialize(db)
        controller = Mock()
        controller.verified_approval.return_value = None
        services = controller.services.return_value
        services.observe.return_value = test_staging.unpublished()
        credentials = {}

        def issue(origin, proof, method, path, body):
            token = object()
            credentials[token] = (origin, method, path, body)
            return token

        def authenticate(token, method, path, body):
            origin, *request = credentials.pop(token)
            self.assertEqual(request, [method, path, body])
            return SimpleNamespace(kind="release-controller", owner=self.owner,
                                   author=self.owner, direct=True, origin=origin)

        controller.authenticate.side_effect = authenticate
        self.bridge.controller = StagingRoute(db, controller, issue)
        exact = EXACT.replace(SHA, test_staging.SHA)
        pending_root = self.sign(exact)
        self.assertTrue(buzz.handle(self.bridge, pending_root))
        self.assertFalse(buzz.progress(self.bridge, self.pending()))
        root = self.sign("Brokkr, deploy Ghost Kitchen to staging.")
        self.assertTrue(buzz.handle(self.bridge, root))
        first = self.sign(exact, root)
        self.assertTrue(buzz.handle(self.bridge, first))
        run = self.pending()
        self.assertIn("Approve run " + run, self.sender.sent[-1][3])
        path = buzz.PATH + run
        paseo = ("paseo", self.agent, "conversation", "request")
        direct = ("buzz", self.agent, self.channel + "/" + root, first)
        approval = SimpleNamespace(run=run, owner=self.owner, request=test_staging.REQUEST,
                                   origins=[paseo], expires=int(time.time()) + 300, revoked=False)
        controller.verified_approval.return_value = approval
        token = issue(paseo, None, "POST", path, approval.request)
        if paseo_first:
            staging.release_route(db, "POST", path, approval.request, token, controller)
        # Same owner and scope alone are insufficient without the verified Buzz origin.
        self.assertTrue(buzz.handle(self.bridge, self.sign(exact + ".", root)))
        self.assertIn("Approve run " + run, self.sender.sent[-1][3])
        self.assertEqual(controller.authenticate.call_count, int(paseo_first))
        approval.origins.append(direct)
        retry = self.sign(exact.replace("buzz-agent buzz-sandbox-reaper",
                                        "buzz-sandbox-reaper buzz-agent"), root)
        self.assertTrue(buzz.handle(self.bridge, retry))
        self.assertFalse(buzz.handle(self.bridge, retry))
        if not paseo_first:
            self.assertIn(run, self.sender.sent[-1][3])
            staging.release_route(db, "POST", path, approval.request, token, controller)
        self.assertTrue(buzz.handle(self.bridge, self.sign("Brokkr, staging status", root)))
        self.assertTrue(buzz.progress(self.bridge, run))
        for message in self.sender.sent[-2:]:
            self.assertEqual(message[:3], (self.agent, self.channel, root))
            self.assertIn("Prior intent recorded", message[3])
        self.assertEqual(set(self.db.execute("SELECT run,origin FROM submissions")),
                         {(run, json.dumps(origin)) for origin in (direct, paseo)})
        # The first thread only requested approval. It becomes a progress
        # destination after its own authorized submission.
        approval.origins.append(("buzz", self.agent, self.channel + "/" + pending_root, pending_root))
        self.assertTrue(buzz.handle(self.bridge, self.sign(exact, pending_root)))
        before = len(self.sender.sent)
        self.assertTrue(buzz.progress(self.bridge, run))
        self.assertCountEqual([m[2] for m in self.sender.sent[before:]], [root, pending_root])
        approval.origins.pop()
        before = len(self.sender.sent)
        self.assertTrue(buzz.progress(self.bridge, run))
        self.assertEqual([m[2] for m in self.sender.sent[before:]], [root])
        approval.revoked = True
        before = len(self.sender.sent)
        self.assertFalse(buzz.progress(self.bridge, run))
        self.assertEqual(len(self.sender.sent), before)
        services.dispatch.assert_called_once()


if __name__ == "__main__":
    unittest.main()

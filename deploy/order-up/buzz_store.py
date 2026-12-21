"""Durable claim, run index and thread binding for buzz_staging. Trusted controller only.

Implements the bridge methods `claim`, `resolve`, `bound_release` and `submission_event` on
the controller database. The `approvals` table is the same one PR 140's reconciler reads.
Only the authenticated approval service writes it; this module never inserts or changes an
approval. Use one autocommit connection per thread (`isolation_level=None`).
"""

import json
import time
from uuid import uuid4

from buzz_staging import Release

PENDING_TTL = 600

SCHEMA = """
CREATE TABLE IF NOT EXISTS approvals(
    run TEXT PRIMARY KEY, owner TEXT NOT NULL, scope TEXT NOT NULL,
    expires INTEGER NOT NULL, revoked INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS buzz_claims(
    event TEXT PRIMARY KEY, owner TEXT NOT NULL, agent TEXT NOT NULL, channel TEXT NOT NULL,
    root TEXT NOT NULL, run TEXT, at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS buzz_pending(
    run TEXT PRIMARY KEY, owner TEXT NOT NULL, scope TEXT NOT NULL, expires INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS buzz_bindings(
    owner TEXT NOT NULL, agent TEXT NOT NULL, channel TEXT NOT NULL, root TEXT NOT NULL,
    scope TEXT NOT NULL, run TEXT NOT NULL, PRIMARY KEY(owner, agent, channel, root));
CREATE TABLE IF NOT EXISTS buzz_entries(
    run TEXT NOT NULL, entry TEXT NOT NULL, ref TEXT NOT NULL, PRIMARY KEY(run, entry, ref));
"""


def _text(scope):
    return json.dumps(scope, sort_keys=True)


class Store:
    def __init__(self, db, clock=time.time):
        if db.isolation_level is not None:
            raise RuntimeError("require an autocommit connection")
        self.db, self.clock = db, clock
        db.executescript(SCHEMA)

    def _tx(self):
        self.db.execute("BEGIN IMMEDIATE")

    def _decision(self, run, owner, scope):
        row = self.db.execute("SELECT owner,scope,expires,revoked FROM approvals WHERE run=?",
                              (run,)).fetchone()
        now = int(self.clock())
        if row is None:
            pending = self.db.execute("SELECT expires FROM buzz_pending WHERE run=? AND owner=? AND scope=?",
                                      (run, owner, scope)).fetchone()
            if pending is None:
                raise PermissionError
            return ("pending" if pending[0] > now else "expired"), pending[0]
        if row[0] != owner or row[1] != scope:
            raise PermissionError
        if row[3]:
            return "revoked", row[2]
        return ("approved" if row[2] > now else "expired"), row[2]

    def claim(self, origin):
        """True only for the first delivery of a signed event ID."""
        cur = self.db.execute("INSERT OR IGNORE INTO buzz_claims VALUES(?,?,?,?,?,NULL,?)",
                              (origin.event, origin.owner, origin.agent, origin.channel, origin.root,
                               int(self.clock())))
        return cur.rowcount == 1

    def claimed(self, origin):
        """True when this exact signed event was claimed for this owner, agent, channel and root."""
        return self.db.execute("SELECT 1 FROM buzz_claims WHERE event=? AND owner=? AND agent=? AND "
                               "channel=? AND root=?", (origin.event, origin.owner, origin.agent,
                                                        origin.channel, origin.root)).fetchone() is not None

    def resolve(self, origin, scope):
        """Bind this thread to the one run for owner and canonical scope, creating it if needed.

        With scope None only an existing binding for this owner, agent, channel and root is read.
        """
        key = origin.owner, origin.agent, origin.channel, origin.root
        self._tx()
        try:
            release = self._resolve(origin, key, scope)
            self.db.execute("COMMIT")
            return release
        except BaseException:
            self.db.execute("ROLLBACK")
            raise

    def _resolve(self, origin, key, scope):
        bound = self.db.execute("SELECT scope,run FROM buzz_bindings WHERE owner=? AND agent=? AND "
                                "channel=? AND root=?", key).fetchone()
        if scope is None:
            if bound is None:
                raise PermissionError
            return self._release(origin.owner, bound[0], bound[1])
        text = _text(scope)
        if bound is not None and bound[0] != text:
            raise PermissionError  # a thread is bound to one scope; use a new thread
        now = int(self.clock())
        # Reuse an active approval for this owner and exact scope, whichever client created it.
        row = self.db.execute("SELECT run FROM approvals WHERE owner=? AND scope=? AND expires>? AND "
                              "revoked=0 ORDER BY expires DESC LIMIT 1", (origin.owner, text, now)).fetchone()
        if row is None:
            row = self.db.execute(
                "SELECT run FROM buzz_pending WHERE owner=? AND scope=? AND expires>? AND run NOT IN "
                "(SELECT run FROM approvals) ORDER BY expires DESC LIMIT 1", (origin.owner, text, now)).fetchone()
        if row is None:
            row = (str(uuid4()),)
            self.db.execute("INSERT INTO buzz_pending VALUES(?,?,?,?)",
                            (row[0], origin.owner, text, now + PENDING_TTL))
        run = row[0]
        self.db.execute("INSERT OR REPLACE INTO buzz_bindings VALUES(?,?,?,?,?,?)", (*key, text, run))
        self.db.execute("INSERT OR IGNORE INTO buzz_entries VALUES(?,?,?)",
                        (run, "buzz", "|".join(key)))
        self.db.execute("UPDATE buzz_claims SET run=? WHERE event=? AND run IS NULL", (run, origin.event))
        return self._release(origin.owner, text, run)

    def _release(self, owner, text, run):
        decision, expires = self._decision(run, owner, text)
        return Release(run, owner, json.loads(text), expires, decision)

    def bound_release(self, origin):
        """Current decision for the run this origin is bound to. Never creates a binding."""
        return self.resolve(origin, None)

    def submission_event(self, run):
        """The first claimed signed Buzz event that bound this run (for progress callbacks)."""
        row = self.db.execute("SELECT event FROM buzz_claims WHERE run=? ORDER BY at, rowid LIMIT 1",
                              (run,)).fetchone()
        if row is None:
            raise PermissionError
        return row[0]

    def request_event(self, origin, run, *, writing):
        """First exact request for this run in this thread, including after approval."""
        key = origin.owner, origin.agent, origin.channel, origin.root
        row = self.db.execute(
            "SELECT event FROM buzz_claims WHERE owner=? AND agent=? AND channel=? AND root=? "
            "AND run=? ORDER BY rowid LIMIT 1", (*key, run)).fetchone()
        if row is None or (writing and not self.db.execute(
                "SELECT 1 FROM buzz_claims WHERE event=? AND run=?", (origin.event, run)).fetchone()):
            raise PermissionError
        return row[0]

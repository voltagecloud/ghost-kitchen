"""Trusted Order Up ingress only. Never load in an agent, tool or coding job."""

import hashlib
import json
import re
import time
from dataclasses import dataclass
from uuid import UUID

from coincurve import PublicKeyXOnly

REPO = "voltagecloud/ghost-kitchen"
PATH = "/api/v1/releases/ghost-kitchen/staging/"
IMAGES = {"buzz-agent", "buzz-sandbox-reaper"}
HELP = ("Specify the full lowercase commit and images for voltagecloud/ghost-kitchen. "
        "Reply with a direct mention and deploy Ghost Kitchen to staging "
        "<40-hex commit> <buzz-agent and/or buzz-sandbox-reaper separated by spaces>.")
UNAVAILABLE = "Cannot confirm staging state. Check Order Up access and request staging status before retrying."


@dataclass(frozen=True)
class Origin:
    owner: str
    agent: str
    channel: str
    root: str
    event: str


@dataclass(frozen=True)
class Access:
    owner: str
    agent: str
    channel: str
    name: str
    authenticated_human: bool
    eligible: bool
    private: bool

    def checked_name(self, origin):
        if ((self.owner, self.agent, self.channel) != (origin.owner, origin.agent, origin.channel)
                or self.authenticated_human is not True or self.eligible is not True
                or self.private is not True or self.owner == self.agent):
            raise PermissionError
        return self.name


@dataclass(frozen=True)
class Release:
    run: str
    owner: str
    scope: dict
    expires: int
    decision: str


def verify(event, expected):
    fields = [event[k] for k in ("pubkey", "created_at", "kind", "tags", "content")]
    raw = json.dumps([0, *fields], ensure_ascii=False, separators=(",", ":"))
    digest = hashlib.sha256(raw.encode()).digest()
    if (event["id"] != expected or digest.hex() != expected or event["kind"] != 9
            or type(event["created_at"]) is not int
            or not re.fullmatch("[a-f0-9]{64}", event["pubkey"])
            or not PublicKeyXOnly(bytes.fromhex(event["pubkey"])).verify(
                bytes.fromhex(event["sig"]), digest)):
        raise PermissionError
    tags = {}
    for tag in event["tags"]:
        if (not isinstance(tag, list) or not all(isinstance(x, str) for x in tag)
                or tag[0] in tags or tag[0] not in ("h", "p", "e")
                or (tag[0] == "e" and tag[2:] != ["", "reply"])
                or (tag[0] != "e" and len(tag) != 2)):
            raise PermissionError
        tags[tag[0]] = tag[1]
    if str(UUID(tags["h"])) != tags["h"] or not re.fullmatch("[a-f0-9]{64}", tags["p"]):
        raise PermissionError
    return Origin(event["pubkey"], tags["p"], tags["h"], tags.get("e", expected), expected)


def command(content, name):
    if not name or not content.startswith(name + ", "):
        raise PermissionError
    return content[len(name) + 2:].removesuffix(".")


def parse_scope(text):
    match = re.fullmatch("deploy Ghost Kitchen to staging ([a-f0-9]{40}) ([a-z -]+)", text)
    if match:
        images = match[2].split(" ")
        if len(images) == len(set(images)) and set(images) <= IMAGES:
            return dict(repository=REPO, environment="staging", sha=match[1], images=sorted(images))
    return None


def render(status, release):
    if status["run"] != release.run or status["approver"] != release.owner:
        raise PermissionError
    # Only controller summaries. Do not forward arbitrary response fields or logs.
    parts = [release.run, status["step"]]
    for key in ("publication", "deployment", "verification"):
        parts.append(key + " " + status[key])
    if status["recovery"] is not None:
        parts.append(status["recovery"])
    if not all(re.fullmatch("[A-Za-z0-9 _.,/-]{1,160}", p) for p in parts):
        raise ValueError
    for link in status["workflows"] + status["prs"]:
        if not re.fullmatch(r"https://github\.com/voltagecloud/(ghost-kitchen/actions/runs|"
                            r"(cd|voltage-terraform)/pull)/[1-9][0-9]*", link):
            raise ValueError
        parts.append(link)
    return " | ".join(parts)


def respond(bridge, origin, text, update=None):
    read = text == "staging status"
    scope = parse_scope(text)
    if not read and not scope:
        if text.startswith("deploy Ghost Kitchen to staging"):
            return HELP
        return ("Nothing changed. Execution is unavailable for this request. "
                "For a read-only review, return to an authorized private session.")
    # Atomic owner + canonical scope lookup shared with Paseo. Reads can only
    # resolve a previously bound release in this exact owner/agent/thread.
    if update is None:
        release = bridge.resolve(origin, scope)
    else:
        release = bridge.bound_release(origin)
        if release.run != update or release.decision != "approved" or not scope:
            raise PermissionError
    if (release.owner != origin.owner or str(UUID(release.run)) != release.run
            or (not read and release.scope != scope)
            or type(release.expires) is not int or release.expires <= time.time()):
        raise PermissionError
    body = release.scope
    canonical = parse_scope("deploy Ghost Kitchen to staging " + body["sha"] + " "
                            + " ".join(body["images"]))
    if not canonical or canonical != body:
        raise PermissionError
    summary = f"{REPO} {body['sha']} {' '.join(body['images'])} staging"
    if release.decision == "pending":
        return (f"{summary}. Approve run {release.run} in authenticated Order Up before "
                f"Unix time {release.expires}, then repeat the exact request here. "
                "Chat replies cannot approve.")
    if release.decision != "approved":
        raise PermissionError
    read = read or update is not None
    status = bridge.request(origin, "GET" if read else "POST", PATH + release.run,
                            None if read else body)
    return summary + " | " + render(status, release)


def handle(bridge, event_id):
    """Consume only trusted local relay notifications. Return False for rejected input."""
    return _deliver(bridge, event_id, None)


def progress(bridge, run):
    """Trusted controller status callback. No event, address or status from a caller."""
    try:
        if str(UUID(run)) != run:
            return False
        delivered = False
        for event_id in bridge.submission_events(run):
            if _deliver(bridge, event_id, run):
                delivered = True
        return delivered
    except Exception:
        return False


def _deliver(bridge, event_id, update):
    try:
        event = bridge.accepted(event_id)
        origin = verify(event, event_id)
        if update is None and not -30 <= time.time() - event["created_at"] <= 300:
            return False
        name = bridge.access(origin).checked_name(origin)
        text = command(event["content"], name)
        if origin.root != event_id:
            root = bridge.accepted(origin.root)
            if verify(root, origin.root) != Origin(origin.owner, origin.agent, origin.channel,
                                                   origin.root, origin.root):
                return False
            if not command(root["content"], name).startswith("deploy Ghost Kitchen to staging"):
                return False
        elif not text.startswith("deploy Ghost Kitchen to staging"):
            return False
        if update is None and bridge.claim(origin) is not True:
            return False
        try:
            message = respond(bridge, origin, text, update)
        except Exception:
            if update is not None:
                return False
            message = UNAVAILABLE
        if bridge.access(origin).checked_name(origin) != name:
            return False
        bridge.reply_private(origin, message)
        return True
    except Exception:
        # The host must count rejected deliveries without recording payloads.
        return False

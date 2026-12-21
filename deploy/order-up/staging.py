"""Controller-only Ghost Kitchen staging reconciler. Never mount its DB in jobs."""

import json
import re
import time
from uuid import UUID

REPO = "voltagecloud/ghost-kitchen"
WORKFLOW = ".github/workflows/images.yml"
AGENT = "buzz-agent"
MANAGER = "buzz-sandbox-reaper"
TARGETS = {MANAGER: "voltagecloud/cd", AGENT: "voltagecloud/voltage-terraform"}


def scope(run, request):
    images = request["images"]
    if (str(UUID(run)) != run or set(request) != {"repository", "environment", "sha", "images"}
            or request["repository"] != REPO or request["environment"] != "staging"
            or not re.fullmatch("[a-f0-9]{40}", request["sha"])
            or not isinstance(images, list) or not images
            or images != sorted(set(images)) or not set(images) <= TARGETS.keys()):
        raise ValueError("invalid staging scope")
    return json.dumps(request, sort_keys=True)


def initialize(db):
    db.executescript("""
        CREATE TABLE IF NOT EXISTS approvals(
            run TEXT PRIMARY KEY, owner TEXT NOT NULL, scope TEXT NOT NULL,
            expires INTEGER NOT NULL, revoked INTEGER NOT NULL DEFAULT 0);
        CREATE TABLE IF NOT EXISTS submissions(
            origin TEXT PRIMARY KEY, run TEXT NOT NULL, owner TEXT NOT NULL,
            scope TEXT NOT NULL, received INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS effects(
            resource TEXT PRIMARY KEY, run TEXT NOT NULL, owner TEXT NOT NULL,
            intent TEXT NOT NULL, created INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS controller(
            id INTEGER PRIMARY KEY CHECK(id=1), generation INTEGER, delivering INTEGER);
        INSERT OR IGNORE INTO controller VALUES(1,0,0);
        CREATE TABLE IF NOT EXISTS reports(run TEXT PRIMARY KEY, status TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS active(id INTEGER PRIMARY KEY CHECK(id=1), run TEXT);
    """)


def dispatch(sha, missing):
    inputs = dict.fromkeys(("paseo_daemon_order_up", "paseo_daemon", "order_up_fleet",
                            "ci_rust", "ci_test_runner", "republish_skills"), False)
    inputs.update(publish=True, expected_sha=sha, buzz_agent=AGENT in missing,
                  buzz_sandbox_reaper=MANAGER in missing)
    return dict(repository=REPO, workflow=WORKFLOW, ref="main", inputs=inputs)


def digest(value):
    return isinstance(value, str) and re.fullmatch("sha256:[0-9a-f]{64}", value)


def plan(request, evidence, drafts=None):
    """Use only complete, fresh controller observations, never MCP input as evidence."""
    sha, images = request["sha"], request["images"]
    result = dict(publication="pending", deployment="pending", verification="pending",
                  workflows=[], prs=[], digests={}, rollback={})

    def stop(step, recovery, action=None):
        result.update(step=step, recovery=recovery)
        return result, action

    if (evidence.get("complete") is not True or evidence.get("sha") != sha
            or evidence.get("repository") != REPO or evidence.get("environment") != "staging"):
        return stop("inventory", "Refresh Actions, staging ECR and infrastructure evidence")
    # A failure on either side of a cutover stops all further writes, even
    # if publication is incomplete or the other image is still rolling out.
    drafts = drafts or {}
    pins = evidence["pins"]
    failed = []
    for image in images:
        pin = pins[image]
        if image in drafts:
            result["rollback"][image] = drafts[image]["previous"]
        if pin["failed"] is True:
            failed.append(image)
    if failed:
        result["deployment"] = "failed"
        for image in images:
            pin = pins[image]
            pr = pin.get("pr")
            if (pin.get("repository") == TARGETS[image] and pr and digest(pr.get("previous"))
                    and pr.get("digest") == evidence["ecr"][image].get("digest")):
                result["rollback"].setdefault(image, pr["previous"])
        return stop("rollout " + failed[0], "Freeze further changes and review rollback pins")
    if any(pins[image]["failed"] is not False for image in images):
        return stop("inventory", "Refresh rollout failure evidence")
    published = set()
    successful = set()
    for run in evidence["runs"]:
        if (run["sha"] != sha or run["workflow"] != WORKFLOW or run["repository"] != REPO
                or run["ref"] != "refs/heads/main" or type(run["id"]) is not int):
            return stop("workflow identity", "Resolve inconsistent Actions evidence")
        result["workflows"].append(f"https://github.com/{REPO}/actions/runs/{run['id']}")
        if run["conclusion"] is None:
            return stop("workflow running", "Wait for completion and refresh digests")
        if run["conclusion"] not in ("success", "failure", "cancelled", "timed_out"):
            return stop("workflow conclusion", "Review unexpected workflow result")
        for image in set(run["jobs"]) & set(images):
            job = run["jobs"][image]
            if (job["conclusion"] == "success" and digest(job["digest"])
                    and job["published"] is True):
                published.add((image, job["digest"]))
                if run["conclusion"] == "success":
                    successful.add((image, job["digest"]))
            elif run["conclusion"] != "success":
                result["publication"] = "partial or failed"

    missing = []
    for image in images:
        entry = evidence["ecr"][image]
        if entry["immutable"] is not True or entry["tag"] != "gk-" + sha:
            return stop("registry policy", "Verify staging repository and immutable tag")
        value = entry["digest"]
        if value is None:
            if any(name == image for name, _ in published):
                return stop("digest pending", "Reconcile successful job with ECR")
            missing.append(image)
        elif not digest(value) or (image, value) not in published:
            return stop("provenance " + image, "Resolve job result and ECR digest mismatch")
        else:
            result["digests"][image] = value

    if MANAGER in images and evidence.get("manager_prerequisites") is not True:
        return stop("manager prerequisites", "Verify attestation, gateway adoption and rollback")
    if missing:
        if evidence["main"] != sha:
            return stop("main changed", "Obtain separate approval for a different revision")
        if evidence.get("guard_installed") is not True:
            return stop("workflow guard", "Require reviewed expected_sha gate at approved revision")
        return stop("publish", "Reconcile Actions and ECR before retry",
                    dispatch(sha, missing))

    if not set(result["digests"].items()) <= successful:
        return stop("workflow failed", "Require successful workflow evidence for each immutable digest")
    result["publication"] = "verified"
    if evidence.get("safe_cutover") is not True:
        return stop("cutover policy", "Require drain-before-start and compatible manager/agent pair")
    # No apply or merge capability. Existing deployment owners advance these gates.
    for image, repo in TARGETS.items():
        if image not in images:
            continue
        if image == AGENT and pins.get(MANAGER, {}).get("exclusive_writer") is not True:
            return stop("manager ownership", "Confirm old writers stopped and one healthy writer")
        pin = pins[image]
        target = result["digests"][image]
        if pin["repository"] != repo or not digest(pin["current"]):
            return stop("pin source " + image, "Refresh protected staging base")
        pr = pin["pr"]
        if image in drafts:
            claimed = drafts[image]
            if (claimed["digest"] != target or pr is None
                    or pr["previous"] != claimed["previous"]):
                return stop("PR gates " + image, "Reconcile the recorded draft and rollback pin")
        if pr is not None:
            if type(pr["number"]) is not int or pr["digest"] != target or not digest(pr["previous"]):
                return stop("pin conflict " + image, "Inspect existing staging PR")
            result["prs"].append(f"https://github.com/{repo}/pull/{pr['number']}")
            result["rollback"][image] = pr["previous"]
            if pr["state"] != "merged" or pr["gates_passed"] is not True:
                return stop("PR gates " + image, "Inspect checks, reviews and deployment approval")
            if pin["current"] != target:
                return stop("pin drift " + image, "Reconcile merged PR with protected base")
        elif pin["current"] != target:
            result["rollback"][image] = pin["current"]
            return stop("prepare " + image, "Review digest-only draft and rollback pin",
                        dict(repository=repo, environment="staging", image=image,
                             previous=pin["current"], digest=target))
        if pin["healthy"] is not True or pin["running"] != target:
            return stop("rollout " + image, "Check health and running digest before continuing")
        if image == MANAGER and pin["exclusive_writer"] is not True:
            return stop("manager ownership", "Confirm old writers stopped and one healthy writer")
    result["deployment"] = "healthy"
    if AGENT in images and evidence.get("fresh_sandbox") != result["digests"][AGENT]:
        return stop("fresh sandbox", "Observe a new post-rollout sandbox and verify its image")
    result["verification"] = "verified"
    return stop("complete", None)


def authorize(db, run, owner, expected):
    approved = db.execute(
        "SELECT 1 FROM approvals WHERE run=? AND owner=? AND scope=? "
        "AND expires>? AND revoked=0", (run, owner, expected, int(time.time()))).fetchone()
    if not approved:
        raise PermissionError("active owner approval required")


def report(db, run):
    row = db.execute("SELECT status FROM reports WHERE run=?", (run,)).fetchone()
    return json.loads(row[0]) if row else None


def record(db, status):
    db.execute("INSERT OR REPLACE INTO reports VALUES(?,?)",
               (status["run"], json.dumps(status)))
    return status


def reconcile(db, principal, run, request, observe, services=None, *, verify=None):
    """Reserve before reads. Only the current generation can enter delivery."""
    if db.isolation_level is None or db.in_transaction:
        raise RuntimeError("require dedicated transactional connection")
    if principal.kind != "release-controller":
        raise PermissionError("dedicated release identity required")
    expected = scope(run, request)
    with db:
        db.execute("BEGIN IMMEDIATE")
        authorize(db, run, principal.owner, expected)
        prior = report(db, run)
        if prior and (prior["deployment"] == "failed" or prior["step"] == "complete"):
            return prior, None
        active = db.execute("SELECT run FROM active").fetchone()
        if active and active[0] != run:
            raise RuntimeError("reconcile active staging release first")
        generation, busy = db.execute("SELECT generation, delivering FROM controller").fetchone()
        if busy:
            return prior, None
        # Reserve staging before observing work recovered from an earlier worker.
        db.execute("INSERT OR IGNORE INTO active VALUES(1,?)", (run,))
        intents = (json.loads(row[0]) for row in db.execute(
            "SELECT intent FROM effects WHERE run=?", (run,)))
        drafts = {item["image"]: item for item in intents if "image" in item}
        generation += 1
        db.execute("UPDATE controller SET generation=?", (generation,))

    status = dict(run=run, approver=principal.owner, publication="pending",
                  workflows=[], prs=[], rollback={k: v["previous"] for k, v in drafts.items()},
                  deployment="pending", verification="pending", step="inventory",
                  recovery="Refresh staging observations before retry")
    intent = None
    try:
        status, intent = plan(request, observe(), drafts)
        status.update(run=run, approver=principal.owner)
        if intent and services is not None and "workflow" not in intent:
            source, selector, base = services.read_staging_pin(intent["image"])
            draft = prepare_pr(intent, source, selector)
    except Exception:
        if intent:
            status.update(step="pin preparation " + intent["image"],
                          recovery="Refresh staging base and selector then retry")
        intent = None

    with db:
        db.execute("BEGIN IMMEDIATE")
        authorize(db, run, principal.owner, expected)
        if db.execute("SELECT generation FROM controller").fetchone()[0] != generation:
            status.update(step="superseded", recovery="Read latest controller status",
                          verification="pending")
            return status, None
        if prior:
            # Preserve history for recovery. Only this observation can satisfy a gate.
            status["rollback"] = prior["rollback"] | status["rollback"]
            status["prs"] = list(dict.fromkeys(prior["prs"] + status["prs"]))
        if status["step"] == "complete":
            db.execute("DELETE FROM active WHERE run=?", (run,))
        if not intent:
            return record(db, status), None
        resources = ([request["sha"] + ":" + image for image in request["images"]
                      if image not in status["digests"]] if "workflow" in intent
                     else [intent["image"] + ":" + intent["digest"]])
        for key in resources:
            if db.execute("SELECT 1 FROM effects WHERE resource=?", (key,)).fetchone():
                status["recovery"] = "Prior intent recorded. Reconcile external state, do not resend"
                return record(db, status), None
        db.executemany("INSERT INTO effects VALUES(?,?,?,?,?)", [
            (key, run, principal.owner, json.dumps(intent), int(time.time()))
            for key in resources])
        if services is None:
            return record(db, status), intent
        db.execute("UPDATE controller SET delivering=1")
        recovery = status["recovery"]
        status["recovery"] = "Unconfirmed write. Inspect Actions or draft branch before recovery"
        record(db, status)

    # The durable delivery flag excludes new observations even across a crash.
    try:
        authorize(db, run, principal.owner, expected)
        if verify:
            verify()
        if "workflow" in intent:
            services.dispatch(run, intent)
        else:
            services.open_draft(run, intent["repository"], base, draft)
        status["recovery"] = recovery
    except Exception:
        # Never expose transport diagnostics or retry an ambiguous write.
        pass
    with db:
        db.execute("UPDATE controller SET delivering=0")
        return record(db, status), None


def prepare_pr(intent, source, selector):
    """selector is an operator-owned, exact staging line with one {digest} slot."""
    image = intent["image"]
    if (intent["repository"] != TARGETS[image] or intent["environment"] != "staging"
            or not digest(intent["previous"]) or not digest(intent["digest"])
            or selector.count("{digest}") != 1 or len(selector.splitlines()) != 1):
        raise ValueError("invalid staging pin")
    lines = source.splitlines(keepends=True)
    original = selector.replace("{digest}", intent["previous"])
    matches = [i for i, line in enumerate(lines) if line.rstrip("\r\n") == original]
    if len(matches) != 1:
        raise ValueError("ambiguous or stale staging pin")
    index = matches[0]
    lines[index] = lines[index].replace(original, selector.replace("{digest}", intent["digest"]))
    return dict(branch=f"order-up/staging/{image}-{intent['digest'][7:]}",
                title=f"Pin staging {image} to {intent['digest']}",
                body=f"Rollback {image} to {intent['previous']}", draft=True,
                content="".join(lines))


def advance(db, principal, run, request, services, *, verify=None):
    """Single controller tick. External adapters must disable automatic write retries."""
    return reconcile(db, principal, run, request, services.observe, services, verify=verify)[0]


def release_route(db, method, path, body, credentials, controller):
    """Controller adapter. Authenticate the exact request including origin proof."""
    prefix = "/api/v1/releases/ghost-kitchen/staging/"
    run = path.removeprefix(prefix)
    if not path.startswith(prefix) or str(UUID(run)) != run:
        raise ValueError("invalid route")
    if method not in ("GET", "POST") or (method == "GET" and body is not None):
        raise ValueError("invalid request")
    principal = controller.authenticate(credentials, method, path, body)
    if principal.kind != "release-controller":
        raise PermissionError("release identity required")
    # The trusted feed verifies the signed human decision and current revocation.
    approval = controller.verified_approval(run, principal.owner)
    if (approval.run != run or approval.owner != principal.owner
            or approval.revoked is not False or approval.expires <= time.time()):
        raise PermissionError("active owner approval required")
    expected = scope(run, approval.request)
    # The authenticated origin is derived from verified ingress metadata only.
    # An approval may explicitly bind several entry points to one release.
    origin = principal.origin
    if (principal.direct is not True or principal.author != principal.owner
            or origin[0] not in ("buzz", "paseo") or len(origin) != 4
            or not all(isinstance(value, str) and value for value in origin)
            or origin not in approval.origins):
        raise PermissionError("unbound release origin")
    if method == "GET":
        authorize(db, run, principal.owner, expected)
        return report(db, run)
    if scope(run, body) != expected:
        raise PermissionError("approval scope mismatch")
    with db:
        key = json.dumps(origin)
        db.execute("INSERT OR IGNORE INTO submissions VALUES(?,?,?,?,?)",
                   (key, run, principal.owner, expected, int(time.time())))
        previous = db.execute("SELECT run,owner,scope FROM submissions WHERE origin=?",
                              (key,)).fetchone()
        if tuple(previous) != (run, principal.owner, expected):
            raise PermissionError("origin already consumed")
        db.execute("INSERT OR IGNORE INTO approvals VALUES(?,?,?,?,0)",
                   (run, principal.owner, expected, approval.expires))
        authorize(db, run, principal.owner, expected)
    return resume_release(db, run, controller)


def resume_release(db, run, controller):
    """Trusted worker tick for an already admitted request. Never accept a job body."""
    row = db.execute("SELECT owner,scope FROM submissions WHERE run=? LIMIT 1",
                     (run,)).fetchone()
    if not row:
        raise PermissionError("missing release submission")
    owner, expected = row
    from types import SimpleNamespace
    principal = SimpleNamespace(kind="release-controller", owner=owner)

    def verify():
        approval = controller.verified_approval(run, owner)
        if (approval.run != run or approval.owner != owner or approval.revoked is not False
                or not approval.expires > time.time() or scope(run, approval.request) != expected):
            raise PermissionError("inactive release")
        origins = db.execute("SELECT origin FROM submissions WHERE run=? AND owner=? AND scope=?",
                             (run, owner, expected))
        if not any(tuple(json.loads(row[0])) in approval.origins for row in origins):
            raise PermissionError("no active submission origin")

    verify()
    return advance(db, principal, run, json.loads(expected), controller.services(run, expected),
                   verify=verify)

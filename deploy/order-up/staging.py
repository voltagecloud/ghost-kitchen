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
        CREATE TABLE IF NOT EXISTS effects(
            resource TEXT PRIMARY KEY, run TEXT NOT NULL, owner TEXT NOT NULL,
            intent TEXT NOT NULL, created INTEGER NOT NULL);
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


def plan(request, evidence):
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
                    successful.add(image)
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

    if not successful:
        return stop("workflow failed", "Inspect failed checks before accepting partial results")
    result["publication"] = "verified"
    if evidence.get("safe_cutover") is not True:
        return stop("cutover policy", "Require drain-before-start and compatible manager/agent pair")
    # No apply or merge capability. Existing deployment owners advance these gates.
    for image, repo in TARGETS.items():
        if image not in images:
            continue
        pin = evidence["pins"][image]
        target = result["digests"][image]
        if pin["repository"] != repo or not digest(pin["current"]):
            return stop("pin source " + image, "Refresh protected staging base")
        pr = pin["pr"]
        if pr is not None:
            if type(pr["number"]) is not int or pr["digest"] != target or not digest(pr["previous"]):
                return stop("pin conflict " + image, "Inspect existing staging PR")
            result["prs"].append(f"https://github.com/{repo}/pull/{pr['number']}")
            result["rollback"][image] = pr["previous"]
            if pr["state"] != "merged" or pr["gates_passed"] is not True:
                return stop("PR gates " + image, "Inspect checks, reviews and deployment approval")
            if pin["current"] != target:
                return stop("pin drift " + image, "Reconcile merged PR with protected base")
        elif pin["current"] != target and pin["failed"] is False:
            result["rollback"][image] = pin["current"]
            return stop("prepare " + image, "Review digest-only draft and rollback pin",
                        dict(repository=repo, environment="staging", image=image,
                             previous=pin["current"], digest=target))
        if pin["failed"] is not False:
            result["deployment"] = "failed"
            return stop("rollout " + image, "Freeze further changes and review rollback pins")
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


def reconcile(db, principal, run, request, observe):
    """Return an intent once. Call only within the trusted controller service."""
    if db.isolation_level is None or db.in_transaction:
        raise RuntimeError("require dedicated transactional connection")
    if principal.kind != "release-controller":
        raise PermissionError("dedicated release identity required")
    expected = scope(run, request)
    authorize(db, run, principal.owner, expected)
    # Do not hold a write lock over network reads. Revocation must remain available.
    evidence = observe()
    with db:
        db.execute("BEGIN IMMEDIATE")
        authorize(db, run, principal.owner, expected)
        active = db.execute("SELECT run FROM active").fetchone()
        if active and active[0] != run:
            raise RuntimeError("reconcile active staging release first")
        status, intent = plan(request, evidence)
        status.update(run=run, approver=principal.owner)
        if status["step"] == "complete":
            db.execute("DELETE FROM active WHERE run=?", (run,))
        if intent:
            resources = ([request["sha"] + ":" + image for image in request["images"]
                          if image not in status["digests"]] if "workflow" in intent
                         else [intent["image"] + ":" + intent["digest"]])
            for key in resources:
                if db.execute("SELECT 1 FROM effects WHERE resource=?", (key,)).fetchone():
                    status["recovery"] = "Prior intent recorded. Reconcile external state, do not resend"
                    return status, None
            db.execute("INSERT OR IGNORE INTO active VALUES(1,?)", (run,))
            db.executemany("INSERT INTO effects VALUES(?,?,?,?,?)", [
                (key, run, principal.owner, json.dumps(intent), int(time.time()))
                for key in resources])
        return status, intent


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


def advance(db, principal, run, request, services):
    """Single controller tick. External adapters must disable automatic write retries."""
    status, intent = reconcile(db, principal, run, request, services.observe)
    if intent is None:
        return status
    try:
        if "workflow" in intent:
            authorize(db, run, principal.owner, scope(run, request))
            services.dispatch(run, intent)
        else:
            source, selector, base = services.read_staging_pin(intent["image"])
            draft = prepare_pr(intent, source, selector)
            authorize(db, run, principal.owner, scope(run, request))
            services.open_draft(run, intent["repository"], base, draft)
    except PermissionError:
        raise
    except Exception:
        # Transport errors may contain credentials or follow a successful write.
        status["recovery"] = "Unconfirmed write. Inspect Actions or draft branch before recovery"
    return status

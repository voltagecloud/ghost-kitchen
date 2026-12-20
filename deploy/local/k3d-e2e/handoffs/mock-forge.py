#!/usr/bin/env python3
"""In-cluster local Git Smart HTTP + Mock GitHub REST API forge for k3d E2E handoffs.

Serves both:
  1. Bare Git repository `/voltagecloud/ghost-kitchen.git` via `git http-backend`
     (clone, fetch, push, and `refs/pull/<n>/head`).
  2. Minimal GitHub REST API for `voltagecloud/ghost-kitchen`:
     - GET  /repos/voltagecloud/ghost-kitchen
     - GET  /repos/voltagecloud/ghost-kitchen/pulls
     - POST /repos/voltagecloud/ghost-kitchen/pulls
     - GET  /repos/voltagecloud/ghost-kitchen/pulls/<n>
     - PATCH /repos/voltagecloud/ghost-kitchen/pulls/<n>
     - POST /repos/voltagecloud/ghost-kitchen/issues/<n>/comments
     - GET  /repos/voltagecloud/ghost-kitchen/issues/<n>/comments
     - GET  /repos/voltagecloud/ghost-kitchen/commits/<sha>/check-runs
     - GET  /repos/voltagecloud/ghost-kitchen/commits/<sha>/status
     - GET  /test/state  (inspection endpoint for E2E verifier)
"""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import ssl
import subprocess
import threading
import time
from urllib.parse import parse_qs, urlparse

REPO_ROOT = Path(os.environ.get("MOCK_FORGE_DATA", "/tmp/mock-forge"))
GIT_ROOT = REPO_ROOT / "git"
BARE_REPO = GIT_ROOT / "voltagecloud" / "ghost-kitchen.git"
OWNER_REPO = "voltagecloud/ghost-kitchen"
LOCK = threading.Lock()

STATE = {
    "next_pr": 112,
    "pulls": {},
    "comments": {},
    "checks_mode": "pass",
}


def run(cmd, *, cwd=None, env=None):
    res = subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, text=True)
    if res.returncode != 0:
        raise RuntimeError(f"cmd failed ({res.returncode}): {cmd}\n{res.stdout}\n{res.stderr}")
    return res.stdout.strip()


def find_git_http_backend():
    for candidate in [
        "/usr/libexec/git-core/git-http-backend",
        "/usr/lib/git-core/git-http-backend",
    ]:
        if os.path.isfile(candidate):
            return candidate
    out = run(["git", "--exec-path"])
    path = os.path.join(out, "git-http-backend")
    if os.path.isfile(path):
        return path
    raise RuntimeError("git-http-backend not found")


GIT_HTTP_BACKEND = find_git_http_backend()


def seed_repo():
    if BARE_REPO.exists():
        return
    BARE_REPO.parent.mkdir(parents=True, exist_ok=True)
    run(["git", "init", "--bare", "--initial-branch=main", str(BARE_REPO)])
    run(["git", "-C", str(BARE_REPO), "config", "http.receivepack", "true"])
    run(["git", "-C", str(BARE_REPO), "config", "receive.denyNonFastForwards", "false"])

    work = REPO_ROOT / "seed-work"
    work.mkdir(parents=True, exist_ok=True)
    git_env = {
        **os.environ,
        "GIT_AUTHOR_NAME": "K3d Seed",
        "GIT_AUTHOR_EMAIL": "seed@example.invalid",
        "GIT_COMMITTER_NAME": "K3d Seed",
        "GIT_COMMITTER_EMAIL": "seed@example.invalid",
    }
    run(["git", "init", "--initial-branch=main"], cwd=work, env=git_env)
    (work / "README.md").write_text("# Ghost Kitchen K3d Test Repo\n")
    (work / "docs").mkdir(exist_ok=True)
    (work / "docs" / "notes.md").write_text("# Notes\nInitial baseline.\n")
    (work / ".order-up.toml").write_text(
        'version = 2\n'
        '[stages.quick]\n'
        'name = "Quick check"\n'
        'trigger = ["quick", "verification"]\n'
        'argv = ["true"]\n'
        'hours = 1\n'
    )
    run(["git", "add", "."], cwd=work, env=git_env)
    run(["git", "commit", "-m", "chore: initial seed commit"], cwd=work, env=git_env)
    run(["git", "remote", "add", "origin", str(BARE_REPO)], cwd=work, env=git_env)
    run(["git", "push", "-u", "origin", "main"], cwd=work, env=git_env)
    base_sha = run(["git", "rev-parse", "HEAD"], cwd=work, env=git_env)

    # Seed PR #111 (reproducing the Ghost Kitchen PR #111 review-only scenario)
    run(["git", "checkout", "-b", "order-up/pa-docs-111"], cwd=work, env=git_env)
    (work / "docs" / "architecture-overview.md").write_text(
        "# Architecture Overview\n\nDocumented Ghost Kitchen + Order Up flow for PR #111.\n"
    )
    run(["git", "add", "docs/architecture-overview.md"], cwd=work, env=git_env)
    run(["git", "commit", "-m", "docs: add architecture overview (PR #111)"], cwd=work, env=git_env)
    pr111_sha = run(["git", "rev-parse", "HEAD"], cwd=work, env=git_env)
    run(["git", "push", "origin", "order-up/pa-docs-111"], cwd=work, env=git_env)
    run(["git", "-C", str(BARE_REPO), "update-ref", "refs/pull/111/head", pr111_sha])

    now = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    STATE["pulls"][111] = {
        "number": 111,
        "id": 111,
        "node_id": "PR_kwDO_111",
        "url": f"https://github.com/{OWNER_REPO}/pull/111",
        "html_url": f"https://github.com/{OWNER_REPO}/pull/111",
        "state": "open",
        "draft": True,
        "title": "docs: add architecture overview and correct stale agent-stack docs",
        "body": "Seeded PR #111 for k3d review-only handoff verification.",
        "created_at": now,
        "updated_at": now,
        "merged_at": None,
        "closed_at": None,
        "head": {"ref": "order-up/pa-docs-111", "sha": pr111_sha},
        "base": {"ref": "main", "sha": base_sha},
        "user": {"login": "k3d-e2e-dev"},
    }
    STATE["comments"][111] = []
    print(f"[mock-forge] seeded bare repo at {BARE_REPO} main={base_sha[:8]} PR#111={pr111_sha[:8]}", flush=True)


def git_ref_sha(ref):
    try:
        return run(["git", "-C", str(BARE_REPO), "rev-parse", ref])
    except Exception:
        return ""


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        print(f"[mock-forge] {self.command} {self.path} -> " + (fmt % args), flush=True)

    def send_json(self, code, payload):
        body = json.dumps(payload).encode("utf-8")
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def read_body(self):
        length = int(self.headers.get("Content-Length", "0") or "0")
        return self.rfile.read(length) if length > 0 else b""

    def handle_git_http(self):
        parsed = urlparse(self.path)
        body = self.read_body()
        env = {
            **os.environ,
            "GIT_PROJECT_ROOT": str(GIT_ROOT),
            "GIT_HTTP_EXPORT_ALL": "1",
            "PATH_INFO": parsed.path,
            "QUERY_STRING": parsed.query,
            "REQUEST_METHOD": self.command,
            "CONTENT_TYPE": self.headers.get("Content-Type", ""),
            "CONTENT_LENGTH": str(len(body)),
            "REMOTE_USER": "k3d-e2e-dev",
            "REMOTE_ADDR": self.client_address[0],
        }
        proc = subprocess.run([GIT_HTTP_BACKEND], input=body, env=env, capture_output=True)
        raw = proc.stdout
        sep = b"\r\n\r\n" if b"\r\n\r\n" in raw else b"\n\n"
        if sep not in raw:
            self.send_json(500, {"error": "git-http-backend failed", "stderr": proc.stderr.decode("utf-8", "replace")})
            return
        hdr_bytes, resp_body = raw.split(sep, 1)
        status = 200
        headers = []
        for line in hdr_bytes.decode("utf-8", "replace").splitlines():
            if not line or ":" not in line:
                continue
            k, v = line.split(":", 1)
            if k.lower() == "status":
                status = int(v.strip().split()[0])
            else:
                headers.append((k.strip(), v.strip()))
        self.send_response(status)
        for k, v in headers:
            if k.lower() != "content-length":
                self.send_header(k, v)
        self.send_header("Content-Length", str(len(resp_body)))
        self.end_headers()
        self.wfile.write(resp_body)

    def do_GET(self):
        parsed = urlparse(self.path)
        path = parsed.path
        if path.startswith(f"/{OWNER_REPO}.git"):
            return self.handle_git_http()
        if path == "/healthz":
            return self.send_json(200, {"ok": True})
        if path == "/test/state":
            with LOCK:
                return self.send_json(200, STATE)
        if path == f"/repos/{OWNER_REPO}":
            return self.send_json(200, {
                "full_name": OWNER_REPO,
                "default_branch": "main",
                "private": False,
                "html_url": f"https://github.com/{OWNER_REPO}",
            })
        if path == f"/repos/{OWNER_REPO}/pulls":
            qs = parse_qs(parsed.query)
            state_filter = (qs.get("state") or ["open"])[0]
            head_filter = (qs.get("head") or [None])[0]
            with LOCK:
                items = list(STATE["pulls"].values())
            if state_filter != "all":
                items = [p for p in items if p["state"] == state_filter]
            if head_filter:
                branch = head_filter.split(":", 1)[-1]
                items = [p for p in items if p["head"]["ref"] == branch]
            return self.send_json(200, items)
        prefix_pull = f"/repos/{OWNER_REPO}/pulls/"
        if path.startswith(prefix_pull):
            rest = path[len(prefix_pull):]
            if rest.endswith("/reviews") or rest.endswith("/comments"):
                return self.send_json(200, [])
            if rest.isdigit():
                num = int(rest)
                with LOCK:
                    pr = STATE["pulls"].get(num)
                if not pr:
                    return self.send_json(404, {"message": "Not Found"})
                # Refresh head SHA from bare repo if branch updated
                ref_sha = git_ref_sha(f"refs/heads/{pr['head']['ref']}") or git_ref_sha(f"refs/pull/{num}/head")
                if ref_sha:
                    pr["head"]["sha"] = ref_sha
                return self.send_json(200, pr)
        prefix_issues = f"/repos/{OWNER_REPO}/issues/"
        if path.startswith(prefix_issues) and path.endswith("/comments"):
            num_str = path[len(prefix_issues):-len("/comments")]
            if num_str.isdigit():
                with LOCK:
                    return self.send_json(200, STATE["comments"].get(int(num_str), []))
        prefix_commits = f"/repos/{OWNER_REPO}/commits/"
        if path.startswith(prefix_commits) and path.endswith("/check-runs"):
            sha = path[len(prefix_commits):-len("/check-runs")]
            conclusion = "success" if STATE["checks_mode"] == "pass" else "failure"
            now = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
            return self.send_json(200, {
                "total_count": 1,
                "check_runs": [{
                    "id": 1001,
                    "name": "CI Result",
                    "app": {"id": 15368, "slug": "github-actions"},
                    "head_sha": sha,
                    "status": "completed",
                    "conclusion": conclusion,
                    "started_at": now,
                    "completed_at": now,
                    "details_url": f"https://github.com/{OWNER_REPO}/actions/runs/1001/job/1001",
                    "html_url": f"https://github.com/{OWNER_REPO}/actions/runs/1001",
                }],
            })
        if path.startswith(prefix_commits) and path.endswith("/status"):
            sha = path[len(prefix_commits):-len("/status")]
            st = "success" if STATE["checks_mode"] == "pass" else "failure"
            return self.send_json(200, {"state": st, "sha": sha, "statuses": []})
        return self.send_json(404, {"message": f"Not Found: {path}"})

    def do_POST(self):
        parsed = urlparse(self.path)
        path = parsed.path
        if path.startswith(f"/{OWNER_REPO}.git"):
            return self.handle_git_http()
        body = self.read_body()
        data = json.loads(body.decode("utf-8") or "{}")
        if path == f"/repos/{OWNER_REPO}/pulls":
            head_ref = data.get("head", "")
            base_ref = data.get("base", "main")
            head_sha = git_ref_sha(f"refs/heads/{head_ref}")
            base_sha = git_ref_sha(f"refs/heads/{base_ref}")
            now = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
            with LOCK:
                num = STATE["next_pr"]
                STATE["next_pr"] += 1
                pr = {
                    "number": num,
                    "id": num,
                    "node_id": f"PR_kwDO_{num}",
                    "url": f"https://github.com/{OWNER_REPO}/pull/{num}",
                    "html_url": f"https://github.com/{OWNER_REPO}/pull/{num}",
                    "state": "open",
                    "draft": bool(data.get("draft", False)),
                    "title": data.get("title", f"PR #{num}"),
                    "body": data.get("body", ""),
                    "created_at": now,
                    "updated_at": now,
                    "merged_at": None,
                    "closed_at": None,
                    "head": {"ref": head_ref, "sha": head_sha},
                    "base": {"ref": base_ref, "sha": base_sha},
                    "user": {"login": "k3d-e2e-dev"},
                }
                STATE["pulls"][num] = pr
                STATE["comments"][num] = []
            if head_sha:
                run(["git", "-C", str(BARE_REPO), "update-ref", f"refs/pull/{num}/head", head_sha])
            return self.send_json(201, pr)
        prefix_issues = f"/repos/{OWNER_REPO}/issues/"
        if path.startswith(prefix_issues) and path.endswith("/comments"):
            num = int(path[len(prefix_issues):-len("/comments")])
            comment = {
                "id": int(time.time() * 1000),
                "body": data.get("body", ""),
                "html_url": f"https://github.com/{OWNER_REPO}/pull/{num}#issuecomment-1",
                "user": {"login": "k3d-e2e-dev"},
            }
            with LOCK:
                STATE["comments"].setdefault(num, []).append(comment)
            return self.send_json(201, comment)
        if path == "/graphql":
            query = data.get("query", "")
            variables = data.get("variables", {})
            if "markPullRequestReadyForReview" in query:
                pr_id = variables.get("id") or variables.get("pullRequestId", "")
                with LOCK:
                    for pr in STATE["pulls"].values():
                        if pr["node_id"] == pr_id:
                            pr["draft"] = False
                            return self.send_json(200, {
                                "data": {
                                    "markPullRequestReadyForReview": {
                                        "pullRequest": {"id": pr_id, "isDraft": False}
                                    }
                                }
                            })
            if "pullRequest(number:" in query:
                num = int(variables.get("number", 0))
                with LOCK:
                    pr = STATE["pulls"].get(num)
                if pr:
                    ref_sha = git_ref_sha(f"refs/heads/{pr['head']['ref']}") or pr["head"]["sha"]
                    pr["head"]["sha"] = ref_sha
                    conclusion = "SUCCESS" if STATE["checks_mode"] == "pass" else "FAILURE"
                    node = {
                        "id": pr["node_id"],
                        "number": pr["number"],
                        "url": pr["html_url"],
                        "state": pr["state"].upper(),
                        "isDraft": pr["draft"],
                        "isCrossRepository": False,
                        "headRefName": pr["head"]["ref"],
                        "baseRefName": pr["base"]["ref"],
                        "headRefOid": ref_sha,
                        "mergeable": "MERGEABLE",
                        "mergeStateStatus": "CLEAN",
                        "reviewDecision": "APPROVED",
                        "changedFiles": 1,
                        "additions": 1,
                        "deletions": 0,
                        "files": {"nodes": [{"path": "docs/notes.md"}], "pageInfo": {"hasNextPage": False}},
                        "allCommits": {"totalCount": 1, "nodes": [{"commit": {"signature": {"isValid": True}}}]},
                        "reviewThreads": {"totalCount": 0, "nodes": []},
                        "commits": {
                            "nodes": [{
                                "commit": {
                                    "oid": ref_sha,
                                    "statusCheckRollup": {
                                        "contexts": {
                                            "pageInfo": {"hasNextPage": False, "endCursor": None},
                                            "nodes": [{
                                                "__typename": "CheckRun",
                                                "databaseId": 1001,
                                                "name": "CI Result",
                                                "status": "COMPLETED",
                                                "conclusion": conclusion,
                                                "completedAt": pr["updated_at"],
                                                "detailsUrl": f"https://github.com/{OWNER_REPO}/actions/runs/1001",
                                                "isRequired": True,
                                                "checkSuite": {
                                                    "app": {"databaseId": 15368},
                                                    "workflowRun": {"databaseId": 1001, "runAttempt": 1},
                                                },
                                            }],
                                        }
                                    },
                                }
                            }]
                        },
                    }
                    return self.send_json(200, {"data": {"repository": {"pullRequest": node}}})
            return self.send_json(200, {"data": {}})
        return self.send_json(404, {"message": f"Not Found: {path}"})

    def do_PATCH(self):
        parsed = urlparse(self.path)
        path = parsed.path
        body = self.read_body()
        data = json.loads(body.decode("utf-8") or "{}")
        prefix_pull = f"/repos/{OWNER_REPO}/pulls/"
        if path.startswith(prefix_pull):
            num = int(path[len(prefix_pull):])
            with LOCK:
                pr = STATE["pulls"].get(num)
                if not pr:
                    return self.send_json(404, {"message": "Not Found"})
                for k in ("title", "body", "state", "draft"):
                    if k in data:
                        pr[k] = data[k]
                pr["updated_at"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
                return self.send_json(200, pr)
        return self.send_json(404, {"message": f"Not Found: {path}"})


def main():
    seed_repo()
    port = int(os.environ.get("MOCK_FORGE_PORT", "8443"))
    cert = os.environ.get("TLS_CERT_FILE")
    key = os.environ.get("TLS_KEY_FILE")
    srv = ThreadingHTTPServer(("0.0.0.0", port), Handler)
    if cert and key:
        ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        ctx.load_cert_chain(certfile=cert, keyfile=key)
        srv.socket = ctx.wrap_socket(srv.socket, server_side=True)
        print(f"[mock-forge] listening TLS on 0.0.0.0:{port}", flush=True)
    else:
        print(f"[mock-forge] listening HTTP on 0.0.0.0:{port}", flush=True)
    srv.serve_forever()


if __name__ == "__main__":
    main()

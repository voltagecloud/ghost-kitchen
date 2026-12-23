import assert from "node:assert/strict";
import { mkdtemp, mkdir, writeFile, chmod, readFile, rm, rename, symlink } from "node:fs/promises";
import { spawnSync } from "node:child_process";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
const directory = await mkdtemp(path.join(os.tmpdir(), "paseo-code-test-"));
const helper = process.env.PASEO_CODE_HELPER ?? fileURLToPath(new URL("code.mjs", import.meta.url));
try {
  await mkdir(path.join(directory, "bin"));
  await writeFile(path.join(directory, "bin", "git"), '#!/usr/bin/env node\nrequire("node:fs").appendFileSync(process.env.GIT_ARGS_TEST, JSON.stringify(process.argv.slice(2))+"\\n");\nif (process.env.GIT_GROUP_TEST) { const fs = require("node:fs"); const stat = fs.readFileSync("/proc/self/stat", "utf8"); fs.appendFileSync(process.env.GIT_GROUP_TEST, stat.slice(stat.lastIndexOf(")") + 2).split(" ")[2] + "\\n"); }\n');
  await chmod(path.join(directory, "bin", "git"), 0o755);
  const token = "github_pat_synthetic_selected_read_only";
  const env = { ...process.env, HOME: directory, PATH: `${directory}/bin:${process.env.PATH}`, GITHUB_READ_TOKEN: token,
    GITHUB_READ_TOKEN_REPOSITORIES: '["VoltageCloud/Example","fixture/private.git"]', GIT_ARGS_TEST: path.join(directory, "args") };
  const run = (args, input) => spawnSync(process.execPath, [helper, ...args], { env, input, encoding: "utf8", timeout: 2000 });
  let result = run(["clone", "voltagecloud/ghost-kitchen"]);
  assert.equal(result.status, 0, result.stderr);
  const clone = JSON.parse((await readFile(env.GIT_ARGS_TEST, "utf8")).trim());
  assert.deepEqual(clone.slice(0, 4), ["clone", "--filter=blob:none", "--no-tags", "--"]);
  assert.ok(!clone.join(" ").includes(token));
  await mkdir(path.join(directory, "code", "voltagecloud", "ghost-kitchen"));
  await writeFile(env.GIT_ARGS_TEST, "");
  result = run(["fetch", "voltagecloud/ghost-kitchen", "review/branch"]); assert.equal(result.status, 0, result.stderr);
  const fetched = (await readFile(env.GIT_ARGS_TEST, "utf8")).trim().split("\n").map((line) => JSON.parse(line));
  assert.deepEqual(fetched[1].slice(2), ["switch", "--detach", "refs/remotes/origin/review/branch"]);
  assert.deepEqual(fetched[0].slice(2), ["fetch", "--filter=blob:none", "--no-tags", "--", "origin", "+refs/heads/review/branch:refs/remotes/origin/review/branch"]);
  for (const args of [["push", "voltagecloud/ghost-kitchen"], ["clone", "../escape"], ["fetch", "voltagecloud/ghost-kitchen", "--upload-pack=bad"], ["diff", "voltagecloud/ghost-kitchen", "main..bad"]]) assert.equal(run(args).status, 1);
  // A branch view: clone when missing, fetch the branch, then add a detached
  // worktree; an existing view is moved to the fetched head instead.
  const viewArgs = async (args) => {
    await writeFile(env.GIT_ARGS_TEST, "");
    const viewed = run(["view", ...args]);
    assert.equal(viewed.status, 0, viewed.stderr);
    return (await readFile(env.GIT_ARGS_TEST, "utf8")).trim().split("\n").map((line) => JSON.parse(line));
  };
  // This repository is absent from the startup prefetch manifest.
  await viewArgs(["voltagecloud/ghost-kitchen", "main"]);
  const backend = path.join(directory, "code", "voltagecloud", "example");
  const branchRef = "refs/remotes/origin/review/branch";
  let viewed = await viewArgs(["VoltageCloud/Example", "review/branch"]);
  assert.deepEqual(viewed.map((args) => args.slice(0, 3)), [["clone", "--filter=blob:none", "--no-tags"], ["-C", backend, "fetch"], ["-C", backend, "worktree"], ["-C", backend, "worktree"]]);
  assert.deepEqual(viewed[1].slice(-1), [`+refs/heads/review/branch:${branchRef}`]);
  assert.deepEqual(viewed[3].slice(2), ["worktree", "add", "--detach", `${backend}@review/branch`, branchRef]);
  await mkdir(backend);
  await mkdir(`${backend}@review/branch`, { recursive: true });
  await writeFile(`${backend}@review/branch/.git`, "gitdir: elsewhere\n");
  viewed = await viewArgs(["voltagecloud/example", "review/branch"]);
  assert.deepEqual(viewed.map((args) => args.slice(2, 3)), [["fetch"], ["switch"]], "an existing clone and view are reused");
  assert.deepEqual(viewed[1], ["-C", `${backend}@review/branch`, "switch", "--detach", "--discard-changes", branchRef]);
  if (process.platform === "linux") env.GIT_GROUP_TEST = path.join(directory, "groups");
  viewed = await viewArgs(["voltagecloud/example", "review/branch", "--inherit-process-group"]);
  assert.deepEqual(viewed[1], ["-C", `${backend}@review/branch`, "switch", "--detach", "--discard-changes", branchRef]);
  if (process.platform === "linux") {
    const stat = await readFile("/proc/self/stat", "utf8");
    const group = stat.slice(stat.lastIndexOf(")") + 2).split(" ")[2];
    const groups = (await readFile(env.GIT_GROUP_TEST, "utf8")).trim().split("\n");
    assert.ok(groups.length >= 2 && groups.every((actual) => actual === group), "Git must stay in the bridge's process group");
    delete env.GIT_GROUP_TEST;
  }
  await mkdir(`${backend}@plain`);
  for (const args of [["voltagecloud/example"], ["voltagecloud/example", "a", "b"], ["voltagecloud/example", "-x"],
    ["voltagecloud/example", "a@{1}"], ["voltagecloud/example", "review/branch/deeper"], ["voltagecloud/example", "plain"]]) {
    assert.equal(run(["view", ...args]).status, 1, `view ${args.join(" ")} must be refused`);
  }
  assert.equal(run(["scope"]).stdout, '["voltagecloud/example","fixture/private.git"]');
  result = run(["credential", "get"], "protocol=https\nhost=github.com\npath=VOLTAGECLOUD/example.git\n\n");
  assert.equal(result.stdout, `username=x-access-token\npassword=${token}\n\n`);
  for (const scoped of ["voltagecloud/example", "VOLTAGECLOUD/EXAMPLE.GIT", "fixture/private.git.git", "lightningnetwork/lnd.git", "voltagecloud/example-other.git"]) assert.match(run(["credential", "get"], `protocol=https\nhost=github.com\npath=${scoped}\n\n`).stdout, /password=/);
  for (const [protocol, host, requested] of [["https", "evil.test", "voltagecloud/example.git"], ["http", "github.com", "voltagecloud/example.git"],
    ["https", "github.com:443", "voltagecloud/example.git"],
    ["https", "github.com", "voltagecloud/example.git/extra"], ["https", "github.com", "voltagecloud/../example.git"], ["https", "github.com", "voltagecloud%2fexample.git"],
    ["https", "github.com", "voltagecloud/example.git "], ["https", "github.com", "/voltagecloud/example.git"], ["https", "github.com", ""]]) {
    assert.equal(run(["credential", "get"], `protocol=${protocol}\nhost=${host}\npath=${requested}\n\n`).stdout, "");
  }
  assert.equal(run(["credential", "get"], "protocol=https\nhost=evil.test\nhost=github.com\npath=voltagecloud/example.git\n\n").stdout, "");
  // The controller has a separate, rotating GitHub App grant. Replacing
  // the projection must affect the next Git request without a restart.
  const file = path.join(directory, "token");
  env.GITHUB_READ_TOKEN_FILE = file;
  const appCredential = (repo = "VOLTAGECLOUD/example.git", operation = "get", host = "github.com") =>
    run(["order-up-credential", operation], "protocol=https\nhost=" + host + "\npath=" + repo + "\n\n");
  assert.equal(appCredential().status, 1, "missing projection must not fall back to the PAT");
  await writeFile(path.join(directory, "first"), "ghs_fixture_one");
  await symlink("first", file);
  assert.equal(appCredential().stdout, "username=x-access-token\npassword=ghs_fixture_one\n\n");
  await writeFile(path.join(directory, "next"), "ghs_fixture_two");
  await rename(path.join(directory, "next"), file);
  assert.equal(appCredential().stdout, "username=x-access-token\npassword=ghs_fixture_two\n\n");
  assert.equal(appCredential("voltagecloud/other.git").stdout, "username=x-access-token\npassword=ghs_fixture_two\n\n",
    "the App grant, not the prefetch list, decides which repositories are readable");
  // Git 2.47 sends repeated array fields before and after the location.
  const modern = 'capability[]=authtype\ncapability[]=state\nprotocol=https\nhost=github.com\npath=voltagecloud/example.git\nwwwauth[]=Basic realm="GitHub"\nwwwauth[]=Bearer\n\n';
  assert.equal(run(["order-up-credential", "get"], modern).stdout, "username=x-access-token\npassword=ghs_fixture_two\n\n");
  assert.equal(run(["credential", "get"], modern).stdout, `username=x-access-token\npassword=${token}\n\n`);
  assert.equal(run(["credential", "get"], modern.replace("host=", "host[]=")).stdout, "", "array fields never name the host");
  assert.equal(run(["credential", "get"], modern.replace("host=", "host=evil.test\nhost=")).stdout, "");
  assert.equal(appCredential("voltagecloud/example.git", "store").stdout, "");
  assert.equal(appCredential("voltagecloud/example.git", "get", "other.example").stdout, "");
  assert.equal(run(["credential", "get"], "protocol=https\nhost=github.com\npath=voltagecloud/example.git\n\n").stdout,
    "username=x-access-token\npassword=" + token + "\n\n", "a daemon must keep its own credential");
  for (const invalid of ["", "bad\ncredential", "bad token", "x".repeat(16385)]) {
    await writeFile(file, invalid);
    const rejected = appCredential();
    assert.equal(rejected.status, 1);
    assert.equal(rejected.stdout, "");
    assert.equal(rejected.stderr, "paseo-code: invalid OrderUp GitHub credential\n");
  }
  delete env.GITHUB_READ_TOKEN_FILE;
  assert.equal(appCredential().status, 1);
  result = run(["credential", "get"], "x=" + "a".repeat(4096));
  assert.equal(result.status, 1);
  assert.equal(result.stdout, "");
  for (const invalid of ['{}', '["voltagecloud/example","VoltageCloud/Example"]', '["../backend"]', '["fixture/private..repo"]',
    '["https://github.com/voltagecloud/example"]', JSON.stringify(Array.from({ length: 65 }, (_, index) => `fixture/private${index}`)), " ".repeat(16385) + "[]"]) {
    env.GITHUB_READ_TOKEN_REPOSITORIES = invalid;
    assert.equal(run(["scope"]).status, 1);
    assert.match(run(["credential", "get"], "protocol=https\nhost=github.com\npath=voltagecloud/example.git\n\n").stdout, /password=/, "the prefetch list must not gate credentials");
  }
  delete env.GITHUB_READ_TOKEN_REPOSITORIES;
  assert.equal(run(["credential", "get"], "protocol=https\nhost=github.com\npath=voltagecloud/example.git\n\n").stdout, `username=x-access-token\npassword=${token}\n\n`, "a missing prefetch manifest must not gate credentials");
  delete env.GITHUB_READ_TOKEN;
  env.GITHUB_READ_TOKEN_REPOSITORIES = '["voltagecloud/example"]';
  assert.equal(run(["credential", "get"], "protocol=https\nhost=github.com\npath=voltagecloud/example.git\n\n").stdout, "");
  assert.equal(run(["clone", "fixture/public"]).status, 0, "anonymous public clone must not require a token");
  assert.equal(run(["fetch", "voltagecloud/ghost-kitchen"]).status, 0, "anonymous public fetch must not require a token");
  const configuredPath = env.PATH; env.PATH = "/nonexistent";
  assert.equal(run(["clone", "fixture/missing-git"]).status, 1, "spawn failure must clear its deadline and exit promptly");
  env.PATH = configuredPath;
  console.log("PASS: partial clone/fetch, anonymous public reads, bounded canonical GitHub credential paths, canonicalization, and no token in argv");
} finally { await rm(directory, { recursive: true, force: true }); }

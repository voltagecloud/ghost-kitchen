#!/usr/bin/env node
// GitHub token permissions, not this convenience command, enforce read access.
import { mkdir, lstat, realpath, open } from "node:fs/promises";
import { spawn } from "node:child_process";
import path from "node:path";

const fail = (message) => { console.error(`paseo-code: ${message}`); process.exitCode = 1; };
const [action, repository, ...args] = process.argv.slice(2);
// The bridge supplies an isolated process group and kills the whole group at
// its deadline. Keep Git and its descendants inside it. Older helpers reject
// this flag before starting Git, so rolling upgrades fail safely.
const inheritGroup = ["clone", "fetch", "diff", "show", "view"].includes(action) && args.at(-1) === "--inherit-process-group";
if (inheritGroup) args.pop();
const canonicalRepository = (value) => {
  if (typeof value !== "string" || !/^[A-Za-z0-9][A-Za-z0-9_.-]{0,99}\/[A-Za-z0-9][A-Za-z0-9_.-]{0,99}$/.test(value) || value.includes("..")) throw new Error("use owner/repository without traversal");
  return value.toLowerCase();
};
const tokenRepositories = () => {
  const raw = process.env.GITHUB_READ_TOKEN_REPOSITORIES ?? "[]";
  try {
    if (Buffer.byteLength(raw) > 16384) throw new Error();
    const entries = JSON.parse(raw);
    if (!Array.isArray(entries) || entries.length > 64) throw new Error();
    const normalized = entries.map(canonicalRepository);
    if (new Set(normalized).size !== entries.length) throw new Error();
    return normalized;
  } catch { throw new Error("GITHUB_READ_TOKEN_REPOSITORIES must contain at most 64 unique owner/repository names in a JSON array of at most 16384 bytes"); }
};
// Only the OrderUp container mounts this projection. Open a fresh handle
// for each Git request so kubelet's atomic symlink swap takes effect.
async function orderUpToken() {
  const file = process.env.GITHUB_READ_TOKEN_FILE;
  if (!file || !path.isAbsolute(file)) throw new Error("missing OrderUp GitHub credential");
  const handle = await open(file, "r");
  try {
    const stat = await handle.stat();
    if (stat.isFile() && stat.size > 0 && stat.size <= 16384) {
      const value = await handle.readFile("utf8");
      if (/^[!-~]{1,16384}$/.test(value)) return value;
    }
    throw new Error("invalid OrderUp GitHub credential");
  } finally {
    await handle.close();
  }
}
try {
  if (action === "scope") {
    if (repository || args.length) throw new Error("scope accepts no arguments");
    process.stdout.write(JSON.stringify(tokenRepositories()));
  } else if (action === "credential" || action === "order-up-credential") {
    // Git invokes this through credential.helper. Never put the token in a URL,
    // process argument, repository config, assistant prompt, or normal output.
    let input = "";
    for await (const chunk of process.stdin) {
      input += chunk;
      if (Buffer.byteLength(input) > 4096) throw new Error("credential request exceeds bound");
    }
    const fields = Object.create(null);
    for (const line of input.split("\n")) {
      if (line === "") continue;
      const at = line.indexOf("=");
      // Git 2.46 and later repeat array fields such as capability[].
      if (at > 2 && line.slice(at - 2, at) === "[]") continue;
      if (at < 1 || Object.hasOwn(fields, line.slice(0, at))) throw new Error("invalid credential request");
      fields[line.slice(0, at)] = line.slice(at + 1);
    }
    let requested;
    try { requested = canonicalRepository(fields.path?.replace(/\.git$/i, "")); } catch { /* Unrecognized paths never receive credentials. */ }
    // The token's own grant decides which repositories it can read. The
    // startup list only controls prefetch.
    if (repository === "get" && fields.protocol === "https" && fields.host === "github.com" && requested) {
      let token = action === "order-up-credential" ? await orderUpToken() : process.env.GITHUB_READ_TOKEN;
      if (token?.startsWith("{")) {
        let tokens;
        try { tokens = JSON.parse(token); } catch { throw new Error("invalid GitHub credentials"); }
        const owner = requested.split("/")[0];
        token = Object.hasOwn(tokens, owner) ? tokens[owner] : tokens[""];
        if (token !== undefined && (typeof token !== "string" || !/^github_pat_[A-Za-z0-9_]+$/.test(token))) {
          throw new Error("invalid GitHub credential");
        }
      }
      if (token) process.stdout.write(`username=x-access-token\npassword=${token}\n\n`);
    }
  } else {
    const normalized = canonicalRepository(repository);
    if (!["clone", "fetch", "diff", "show", "view"].includes(action)) throw new Error("use clone, fetch, diff, show, or view");
    if (args.length > 2 || args.some((ref) => !/^[A-Za-z0-9][A-Za-z0-9_./-]{0,200}$/.test(ref) || /\.\.|\/\/|\/$|\.$|\.lock(?:\/|$)/.test(ref))) throw new Error("invalid branch or revision");
    if (action === "view" && args.length !== 1) throw new Error("view needs one branch");
    const root = path.join(process.env.HOME, "code");
    const directory = path.join(root, normalized);
    await mkdir(path.dirname(directory), { recursive: true, mode: 0o700 });
    if (await realpath(path.dirname(directory)) !== path.dirname(directory)) throw new Error("checkout parent must not be a symlink");
    const exists = (target) => lstat(target).then(() => true, (error) => { if (error.code === "ENOENT") return false; throw error; });
    const present = async (target) => {
      if (!(await exists(target))) return false;
      const info = await lstat(target);
      if (!info.isDirectory() || info.isSymbolicLink() || await realpath(target) !== target) throw new Error("checkout must be a directory");
      return true;
    };
    if (!["clone", "view"].includes(action) && !(await present(directory))) throw new Error("checkout must be a directory");
    const clone = ["clone", "--filter=blob:none", "--no-tags", ...(action === "clone" && args[0] ? ["--branch", args[0]] : []), "--", `https://github.com/${normalized}.git`, directory];
    const fetch = ["-C", directory, "fetch", "--filter=blob:none", "--no-tags", "--", "origin", ...(args[0] ? [`+refs/heads/${args[0]}:refs/remotes/origin/${args[0]}`] : [])];
    let commands;
    if (action === "view") {
      // A detached worktree of the partial clone at <repository>@<branch>:
      // created once, then moved to the fetched branch head. The main
      // checkout stays where it is.
      const view = `${directory}@${args[0]}`;
      const target = `refs/remotes/origin/${args[0]}`;
      const parts = args[0].split("/");
      for (let index = 1; index < parts.length; index++) {
        if (await exists(path.join(`${directory}@${parts.slice(0, index).join("/")}`, ".git"))) throw new Error("branch view would nest inside another view");
      }
      const viewed = await present(view);
      if (viewed && !(await exists(path.join(view, ".git")))) throw new Error("existing directory is not a branch view");
      commands = [...(await present(directory) ? [] : [clone]), fetch, ...(viewed
        ? [["-C", view, "switch", "--detach", "--discard-changes", target]]
        : [["-C", directory, "worktree", "prune"], ["-C", directory, "worktree", "add", "--detach", view, target]])];
    } else {
      commands = [action === "clone" ? clone : action === "fetch" ? fetch : action === "diff"
        ? ["-C", directory, "diff", "--no-ext-diff", "--no-textconv", args[0] ?? "HEAD", args[1] ?? "origin/HEAD", "--"]
        : ["-C", directory, "show", "--no-ext-diff", "--no-textconv", args[0] ?? "HEAD", "--"],
      ...(action === "fetch" && args[0] ? [["-C", directory, "switch", "--detach", `refs/remotes/origin/${args[0]}`]] : [])];
    }
    const safeGitConfig = {
      GIT_CONFIG_COUNT: "3",
      GIT_CONFIG_KEY_0: "core.symlinks",
      GIT_CONFIG_VALUE_0: "false",
      GIT_CONFIG_KEY_1: "core.fsmonitor",
      GIT_CONFIG_VALUE_1: "false",
      GIT_CONFIG_KEY_2: "core.hooksPath",
      GIT_CONFIG_VALUE_2: "/dev/null",
    };
    const deadline = Date.now() + 180000;
    for (const command of commands) {
      const child = spawn("git", command, {
        detached: !inheritGroup,
        stdio: "inherit",
        env: { ...process.env, ...safeGitConfig, GIT_TERMINAL_PROMPT: "0", GIT_OPTIONAL_LOCKS: "0" },
      });
      const kill = () => { try { process.kill(inheritGroup ? child.pid : -child.pid, "SIGKILL"); } catch (error) { if (error.code !== "ESRCH") fail("cannot stop Git process group"); } };
      const timer = setTimeout(kill, Math.max(1, deadline - Date.now()));
      process.once("SIGTERM", kill); process.once("SIGINT", kill);
      let code;
      try { code = await new Promise((resolve, reject) => { child.once("error", reject); child.once("close", resolve); }); }
      finally {
        clearTimeout(timer);
        process.removeListener("SIGTERM", kill); process.removeListener("SIGINT", kill);
      }
      if (code !== 0 || Date.now() >= deadline) { process.exitCode = 1; break; }
    }
  }
} catch (error) { fail(error.message); }

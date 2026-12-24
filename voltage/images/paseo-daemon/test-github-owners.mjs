import { childEnvironment } from "./github-child.mjs";
import { readFileSync } from "node:fs";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const helper = fileURLToPath(new URL("./code.mjs", import.meta.url));
const legacy = "github_pat_legacy";
const scoped = { "example-org": "github_pat_team", "example-user": "github_pat_person" };

function check(tokens, path, expected, host = "github.com") {
  const result = spawnSync(process.execPath, [helper, "credential", "get"], {
    input: `protocol=https\nhost=${host}\npath=${path}\n\n`, encoding: "utf8",
    env: { GITHUB_READ_TOKEN: typeof tokens === "string" ? tokens : JSON.stringify(tokens) },
  });
  assert.equal(result.status, 0);
  assert.ok(result.stderr === "");
  assert.ok(result.stdout === (expected ? `username=x-access-token\npassword=${expected}\n\n` : ""));
}

check(legacy, "Example-Org/project.git", legacy);
check(scoped, "Example-Org/project.git", scoped["example-org"]);
check(scoped, "example-user/project", scoped["example-user"]);
check(scoped, "other/project");
check({ ...scoped, "": legacy }, "other/project", legacy);
check(scoped, "example-org/project", undefined, "other.invalid");
check(scoped, "example-org/../other/project");

// Exercise the launch environment without requiring the controller image.
const startup = readFileSync(new URL("./order-up-start.sh", import.meta.url), "utf8")
  .replace("node /usr/local/lib/paseo-buzz/check-order-up-agents.mjs", 'test -z "${GITHUB_READ_TOKEN+x}${GH_TOKEN+x}${GITHUB_TOKEN+x}${GITHUB_READ_TOKEN_FILE+x}"')
  .replace('exec /usr/local/bin/order-up-server "$@"', `
    test "\${GITHUB_READ_TOKEN-unset}" = "$EXPECTED"
    test -z "\${GH_TOKEN+x}\${GITHUB_TOKEN+x}"
  `);
function controller(value, expected, projected = false, valid = true) {
  const result = spawnSync("sh", ["-c", startup], {
    env: { PATH: process.env.PATH, GITHUB_READ_TOKEN: value, EXPECTED: expected,
      ...(value.startsWith("{") ? { GH_TOKEN: value, GITHUB_TOKEN: value } : {}),
      ...(projected ? { GITHUB_READ_TOKEN_FILE: "/unused" } : {}) },
    encoding: "utf8",
  });
  assert.ok(result.stdout === "" && result.stderr === "");
  assert.equal(result.status === 0, valid);
}
controller(legacy, legacy);
controller(JSON.stringify({ ...scoped, "": legacy }), legacy);
controller(JSON.stringify(scoped), "unset");
controller(JSON.stringify({ ...scoped, "": legacy }), "unset", true);
controller("{invalid", "unset", false, false);

const raw = JSON.stringify({ ...scoped, "": legacy });
const parent = { GH_TOKEN: legacy, GITHUB_TOKEN: legacy, GITHUB_READ_TOKEN: raw, BUZZ_PRIVATE_KEY: "fixture" };
for (const command of ["buzz", "/usr/local/bin/buzz", "paseo", "paseo-code"]) {
  const child = childEnvironment(command, ["scope"], parent, raw);
  assert.ok(!("GH_TOKEN" in child || "GITHUB_TOKEN" in child || "GITHUB_READ_TOKEN" in child));
}
for (const command of ["paseo-code", "/usr/local/bin/paseo-code"]) {
  const child = childEnvironment(command, ["clone", "Example-Org/project"], parent, raw);
  assert.ok(!("BUZZ_PRIVATE_KEY" in child || "GH_TOKEN" in child || "GITHUB_TOKEN" in child));
  assert.ok(child.GITHUB_READ_TOKEN === JSON.stringify({ "example-org": scoped["example-org"] }));
  check(child.GITHUB_READ_TOKEN, "example-org/project", scoped["example-org"]);
  check(child.GITHUB_READ_TOKEN, "example-user/project");
  const fallback = childEnvironment(command, ["fetch", "other/project"], parent, raw);
  check(fallback.GITHUB_READ_TOKEN, "other/project", legacy);
  check(fallback.GITHUB_READ_TOKEN, "example-user/project");
}

// Execute the real watcher launch line with an environment-only stand-in.
const boot = readFileSync(new URL("./entrypoint.sh", import.meta.url), "utf8");
const watcher = boot.split("\n").find(line => line.includes("/agents-watch.mjs"));
const probe = watcher.replace("node /usr/local/lib/paseo-buzz/agents-watch.mjs",
  'sh -c \'test -z "${GITHUB_READ_TOKEN+x}${GH_TOKEN+x}"\'');
assert.equal(spawnSync("sh", ["-c", probe + "\nwait $!"], {
  env: { PATH: process.env.PATH, GH_TOKEN: legacy, GITHUB_READ_TOKEN: raw },
}).status, 0);

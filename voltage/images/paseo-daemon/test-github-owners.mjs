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
  .replace("node /usr/local/lib/paseo-buzz/check-order-up-agents.mjs", ":")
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

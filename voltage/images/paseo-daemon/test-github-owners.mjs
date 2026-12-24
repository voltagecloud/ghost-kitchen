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

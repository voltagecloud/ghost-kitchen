import assert from "node:assert/strict";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";

const prefix = process.env.PASEO_TEST_PREFIX;
assert.ok(prefix, "Set PASEO_TEST_PREFIX; see README.md");
const { build } = createRequire(join(prefix, "package.json"))("esbuild");
const root = await mkdtemp(join(tmpdir(), "buzz-release-check-"));
after(() => rm(root, { recursive: true, force: true }));
const output = join(root, "updates.mjs");
const manifest = JSON.parse(await readFile(new URL("./paseo-plugin.json", import.meta.url), "utf8"));
await build({
  entryPoints: [fileURLToPath(new URL("./server/updates.ts", import.meta.url))],
  outfile: output, bundle: true, platform: "node", format: "esm",
  nodePaths: [join(prefix, "node_modules")],
  plugins: [{ name: "packaged-release", setup(builder) {
    builder.onResolve({ filter: /shared\/release\.json$/ }, () => ({ path: "release", namespace: "fixture" }));
    builder.onLoad({ filter: /.*/, namespace: "fixture" }, () => ({
      contents: 'export default { sourceRevision: "a".repeat(40), platform: "linux", arch: "arm64" };',
    }));
  } }],
});
const { registerBundleUpdates } = await import(pathToFileURL(output).href);
const installedRevision = "a".repeat(40);
const tag = "buzz-cli-bbbbbbbbbbbb";
const revision = "b".repeat(40);
const asset = "buzz-setup-linux-aarch64.tar.gz";

test("bundle check reads fixed release metadata, verifies the supported range, and recovers from failure", async t => {
  const state = join(root, "state");
  const calls = join(root, "calls");
  await writeFile(join(root, "gh"), `#!${process.execPath}
const fs = require("node:fs");
const state = JSON.parse(fs.readFileSync(${JSON.stringify(state)}));
if (process.env.BUZZ_PRIVATE_KEY) process.exit(9);
const args = process.argv.slice(2);
fs.appendFileSync(${JSON.stringify(calls)}, JSON.stringify(args)+"\\n");
if (state.fail) { console.error("private fixture stderr"); process.exit(1); }
if (args.at(-1).endsWith("/releases?per_page=30")) console.log(JSON.stringify(state.releases));
else {
  const path = args.at(-1);
  const release = state.releases.find(row => path.endsWith("/" + row?.tag_name) ||
    path.endsWith("ref=" + row?.target_commitish) || path.endsWith("..." + row?.target_commitish + "?per_page=1"));
  if (!release) process.exit(2);
  const fixture = state.overrides?.[release.tag_name] ?? {};
  if (path.includes("/git/ref/tags/")) console.log(JSON.stringify(fixture.ref ??
    state.ref ?? { object: { type: "commit", sha: release.target_commitish } }));
  else if (path.includes("/compare/")) {
    console.log(JSON.stringify({ status: fixture.comparison ?? "ahead", ahead_by: fixture.ahead ?? 1 }));
  }
  else if (path.includes("/paseo-plugin.json?ref=")) {
    if (fixture.failManifest) process.exit(1);
    console.log(JSON.stringify(fixture.manifest ?? state.manifest));
  } else if (path.includes("/install.sh?ref=")) console.log(fixture.installer ?? state.installer);
  else process.exit(2);
}
`, { mode: 0o700 });
  const previous = { path: process.env.PATH, owner: process.env.BUZZ_PASEO_OWNER, key: process.env.BUZZ_PRIVATE_KEY, auth: process.env.BUZZ_AUTH_TAG };
  process.env.PATH = root;
  process.env.BUZZ_PRIVATE_KEY = "fixture-only";
  delete process.env.BUZZ_PASEO_OWNER;
  delete process.env.BUZZ_AUTH_TAG;
  t.after(() => {
    for (const [name, value] of Object.entries({
      PATH: previous.path, BUZZ_PASEO_OWNER: previous.owner, BUZZ_PRIVATE_KEY: previous.key, BUZZ_AUTH_TAG: previous.auth,
    })) {
      if (value === undefined) delete process.env[name];
      else process.env[name] = value;
    }
  });
  let check;
  registerBundleUpdates({ handle(rpc, handler) {
    assert.equal(rpc.name, "setup.bundle.check");
    check = () => handler({}).then(value => rpc.output.parse(value));
  } }, new AbortController().signal);
  const candidate = {
    tag_name: tag, target_commitish: revision, draft: false, published_at: "2026-12-10T18:10:10Z",
    assets: [asset, `${asset}.sha256`].map(name => ({ name, state: "uploaded", size: 100 })),
  };
  const installer = await readFile(new URL("./install.sh", import.meta.url), "utf8");
  const save = patch => writeFile(state, JSON.stringify({ releases: [candidate], manifest, installer, ...patch }));
  await save({ fail: true });
  assert.deepEqual(await check(), { status: "unavailable" });
  await save({});
  const expected = { status: "available", tag, revision };
  assert.deepEqual(await Promise.all([check(), check()]), [expected, expected]);
  await save({ manifest: { ...manifest, requirements: { paseo: ">=0.20.0 <0.21.0" } } });
  assert.deepEqual(await check(), { status: "incompatible", tag });
  await save({ releases: [{ ...candidate, tag_name: "buzz-cli-aaaaaaaaaaaa", target_commitish: "a".repeat(40) }],
    ref: { object: { sha: "a".repeat(40), type: "commit" } } });
  assert.deepEqual(await check(), { status: "current", tag: "buzz-cli-aaaaaaaaaaaa" });
  await save({ ref: { object: { sha: "c".repeat(40), type: "commit" } } });
  assert.deepEqual(await check(), { status: "unavailable" }, "a moved tag cannot authorize copying");
  await save({ releases: [{ ...candidate, target_commitish: "main" }] });
  assert.deepEqual(await check(), { status: "unavailable" });
  await save({ installer: "#!/bin/bash" });
  assert.deepEqual(await check(), { status: "unavailable" }, "the pinned installer must enforce the revision");
  await save({ releases: [{ ...candidate, tag_name: "https://example.test/release" },
    { ...candidate, assets: [candidate.assets[0]] }] });
  assert.deepEqual(await check(), { status: "unavailable" });
  await save({ releases: [{ ...candidate, assets: [candidate.assets[0], { ...candidate.assets[1], size: 0 }] }] });
  assert.deepEqual(await check(), { status: "unavailable" });
  const listed = (sha, published_at) => ({
    ...candidate, tag_name: `buzz-cli-${sha.repeat(12)}`, target_commitish: sha.repeat(40), published_at,
  });
  const current = listed("a", "2026-12-10T00:39:52Z");
  const older = listed("c", "2026-12-09T18:00:00Z");
  const compatibleFallback = listed("2", "2026-12-10T15:00:00Z");
  const incompatible = listed("d", "2026-12-11T00:00:00Z");
  const missingChecksum = { ...listed("e", "2026-12-12T00:00:00Z"), assets: [candidate.assets[0]] };
  const republishedOlder = listed("f", "2026-12-13T00:00:00Z");
  const lookupFailure = listed("1", "2026-12-14T00:00:00Z");
  const overrides = {
    [candidate.tag_name]: { ahead: 2 },
    [older.tag_name]: { comparison: "behind", installer: "#!/bin/bash" },
    [incompatible.tag_name]: { ahead: 3, manifest: { ...manifest, requirements: { paseo: ">=0.20.0 <0.21.0" } } },
    [republishedOlder.tag_name]: { comparison: "behind" },
    [lookupFailure.tag_name]: { ahead: 4, failManifest: true },
  };
  const releases = [older, current, candidate, incompatible, null, missingChecksum, compatibleFallback, republishedOlder, lookupFailure];
  for (const rows of [releases, [...releases].reverse()]) {
    await save({ releases: rows, overrides });
    assert.deepEqual(await check(), { status: "available", tag, revision }, "select the verified newer release, independent of API order");
  }
  const latePublishedAncestor = { ...compatibleFallback, published_at: "2026-12-15T00:00:00Z" };
  await save({ releases: [latePublishedAncestor, candidate, current], overrides });
  assert.deepEqual(await check(), { status: "available", tag, revision }, "select the furthest compatible revision when two descendants publish out of order");
  const latePublishedCurrent = { ...current, published_at: "2026-12-15T00:00:00Z" };
  await save({ releases: [latePublishedCurrent, candidate], overrides });
  assert.deepEqual(await check(), { status: "available", tag, revision }, "a descendant may publish before the installed ancestor");
  await save({ releases: [older, current, republishedOlder], overrides });
  assert.deepEqual(await check(), { status: "current", tag: current.tag_name }, "never offer a downgrade");
  await save({ releases: [republishedOlder], overrides });
  assert.deepEqual(await check(), { status: "unavailable" }, "never offer a downgrade when the installed release is off the page");
  await save({ releases: [older, current, incompatible], overrides });
  assert.deepEqual(await check(), { status: "incompatible", tag: incompatible.tag_name });
  await save({ releases: [older, current, lookupFailure], overrides });
  assert.deepEqual(await check(), { status: "unavailable" }, "a newer lookup failure must not claim that the installed bundle is current");
  process.env.BUZZ_PASEO_OWNER = "fixture-owner";
  assert.deepEqual(await check(), { status: "unsupported" });
  const logged = (await readFile(calls, "utf8")).trim().split("\n").map(line => JSON.parse(line));
  assert.deepEqual(logged.slice(1, 6).map(args => args.at(-1)), [
    "repos/voltagecloud/ghost-kitchen/releases?per_page=30",
    `repos/voltagecloud/ghost-kitchen/compare/${installedRevision}...${revision}?per_page=1`,
    `repos/voltagecloud/ghost-kitchen/git/ref/tags/${tag}`,
    `repos/voltagecloud/ghost-kitchen/contents/voltage/paseo-setup/paseo-plugin.json?ref=${revision}`,
    `repos/voltagecloud/ghost-kitchen/contents/voltage/paseo-setup/install.sh?ref=${revision}`,
  ]);
  assert.ok(logged.every(args => args[0] === "api" && args[2] === "github.com" && args.at(-1).startsWith("repos/voltagecloud/ghost-kitchen/")));
});

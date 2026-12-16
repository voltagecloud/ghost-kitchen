import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { createHash } from "node:crypto";
import { chmod, mkdir, mkdtemp, readdir, rm, stat, symlink, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";
import { promisify } from "node:util";

// Bundle the production modules the way Paseo compiles the plugin.
const prefix = process.env.PASEO_TEST_PREFIX;
assert.ok(prefix, "Set PASEO_TEST_PREFIX; see README.md");
const { build } = createRequire(join(prefix, "package.json"))("esbuild");
const built = await mkdtemp(join(tmpdir(), "paseo-buzz-identity-build-"));
after(() => rm(built, { recursive: true, force: true }));
const source = (path) => fileURLToPath(new URL(path, import.meta.url));
await build({
  entryPoints: { identity: source("./server/identity.ts"), messages: source("./shared/identity.ts"), contracts: source("./shared/contracts.ts") },
  outdir: built, outExtension: { ".js": ".mjs" }, bundle: true, platform: "node", format: "esm",
  nodePaths: [join(prefix, "node_modules")],
});
const module = (name) => pathToFileURL(join(built, `${name}.mjs`)).href;

const N = 0xfffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141n;
const hex = (value) => value.toString(16).padStart(64, "0");

async function temporaryHome(t) {
  const home = await mkdtemp(join(tmpdir(), "paseo-buzz-identity-"));
  const previousHome = process.env.HOME;
  process.env.HOME = home;
  t.after(async () => {
    if (previousHome === undefined) delete process.env.HOME;
    else process.env.HOME = previousHome;
    await chmod(join(home, ".config", "buzz-paseo-setup"), 0o700).catch(() => {});
    await rm(home, { recursive: true, force: true });
  });
  return home;
}

// A fresh module instance, as after a plugin reload or a daemon restart.
let generation = 0;
const load = () => import(`${module("identity")}?reload=${generation++}`);
const failure = (expected) => (error) => {
  assert.equal(error.name, "Error");
  assert.deepEqual(error.failure, expected);
  return true;
};
// The bundled CLI derives public keys (test-buzz.mjs and the CLI's
// tests/paseo_identity.rs cover it). Here a stand-in records each call.
function recordingDerive() {
  const calls = [];
  const derive = async (privateKey) => { calls.push(privateKey); return createHash("sha256").update(privateKey).digest("hex"); };
  return { derive, calls };
}

test("Paseo publishes one owner-only Ghost Kitchen identity and refuses unsafe files", async (t) => {
  const home = await temporaryHome(t);
  const { createIdentity, readIdentity, readSavedKey } = await load();
  const { derive, calls } = recordingDerive();
  assert.equal(await readSavedKey(), null);
  assert.equal(await readIdentity(derive), null);
  const results = await Promise.all(
    Array.from({ length: 8 }, () => createIdentity(derive)),
  );
  const { privateKey, pubkey } = results[0];
  assert.match(privateKey, /^[a-f0-9]{64}$/);
  assert.ok(results.every((identity) => identity.privateKey === privateKey && identity.pubkey === pubkey));
  // Every public key came from the derivation, never from the plugin.
  assert.ok(calls.length >= 8 && results.every((identity) => identity.pubkey === createHash("sha256").update(identity.privateKey).digest("hex")));

  // A created identity survives a reload.
  const reloaded = await load();
  assert.deepEqual(await reloaded.readIdentity(derive), { privateKey, pubkey });

  const directory = join(home, ".config", "buzz-paseo-setup");
  const keyFile = join(directory, "owner.key");
  assert.deepEqual(await readdir(directory), ["owner.key"]);
  assert.equal((await stat(keyFile)).mode & 0o777, 0o600);
  await chmod(keyFile, 0o644);
  await assert.rejects(createIdentity(derive), failure({ code: "unsafe_file" }));
  await assert.rejects(createIdentity(derive), /folder check/);
  await rm(keyFile);

  // Import keeps the original key; a second import of it reuses the file.
  const nsec = "nsec1vl029mgpspedva04g90vltkh6fvh240zqtv9k0t9af8935ke9laqsnlfe5";
  const nsecHex = "67dea2ed018072d675f5415ecfaed7d2597555e202d85b3d65ea4e58d2d92ffa";
  const imported = await createIdentity(derive, nsec.toUpperCase());
  assert.equal(imported.privateKey, nsecHex);
  assert.deepEqual(await createIdentity(derive, nsecHex), imported);
  await assert.rejects(createIdentity(derive, hex(2n)), failure({ code: "different_identity" }));
  assert.deepEqual(await (await load()).readIdentity(derive), imported);
  assert.equal((await stat(keyFile)).mode & 0o777, 0o600);
  await rm(keyFile);
  await symlink(join(home, "missing"), keyFile);
  await assert.rejects(createIdentity(derive), failure({ code: "unsafe_file" }));
});

test("keys are validated in form and range before any derivation", async () => {
  const { parsePrivateKey } = await load();
  const nsec = "nsec1vl029mgpspedva04g90vltkh6fvh240zqtv9k0t9af8935ke9laqsnlfe5";
  assert.equal(parsePrivateKey(` ${nsec}\n`), "67dea2ed018072d675f5415ecfaed7d2597555e202d85b3d65ea4e58d2d92ffa");
  assert.equal(parsePrivateKey(hex(N - 1n).toUpperCase()), hex(N - 1n));
  for (const bad of [nsec.slice(0, -1) + "p", "Nsec1" + nsec.slice(5), "0".repeat(64), hex(N), "1".repeat(63), "z".repeat(64)]) {
    assert.throws(() => parsePrivateKey(bad), failure({ code: "invalid_key" }), bad);
  }
});

test("a failed derivation saves nothing and keeps its code", async (t) => {
  const home = await temporaryHome(t);
  const { createIdentity, readSavedKey, IdentityError } = await load();
  const keyFile = join(home, ".config", "buzz-paseo-setup", "owner.key");
  for (const refusal of [{ code: "cli_start", cli: "cli_signal" }, { code: "derive_failed" }, { code: "invalid_key" }]) {
    const derive = async () => { throw new IdentityError(refusal); };
    await assert.rejects(createIdentity(derive), failure(refusal));
    await assert.rejects(createIdentity(derive, hex(5n)), failure(refusal));
    assert.equal(await readSavedKey(), null);
    await assert.rejects(stat(keyFile), { code: "ENOENT" });
  }
  // Once the CLI works, the same import succeeds.
  const { derive } = recordingDerive();
  assert.equal((await createIdentity(derive, hex(5n))).privateKey, hex(5n));
});

test("identity code needs no secp256k1 from node:crypto, as on Paseo Desktop", async () => {
  // Paseo Desktop runs plugins on Electron's Node, whose BoringSSL rejects
  // secp256k1. Load the production module with that restriction in place.
  const preload = `data:text/javascript,${encodeURIComponent(`
    import { syncBuiltinESMExports } from "node:module";
    const crypto = process.getBuiltinModule("node:crypto");
    const refuse = (name) => { const error = new Error("unsupported curve " + name); error.code = "ERR_CRYPTO_OPERATION_FAILED"; throw error; };
    const { createECDH, generateKeyPairSync } = crypto;
    crypto.createECDH = (curve) => curve === "secp256k1" ? refuse(curve) : createECDH(curve);
    crypto.generateKeyPairSync = (type, options) => options?.namedCurve === "secp256k1" ? refuse("secp256k1") : generateKeyPairSync(type, options);
    crypto.getCurves = () => ["prime256v1", "secp224r1", "secp384r1", "secp521r1"];
    syncBuiltinESMExports();
  `)}`;
  const home = await mkdtemp(join(tmpdir(), "paseo-buzz-boringssl-"));
  try {
    const script = `
      const { createECDH } = await import("node:crypto");
      let refused = false;
      try { createECDH("secp256k1"); } catch { refused = true; }
      if (!refused) throw new Error("the restriction is not in place");
      const { createIdentity, readIdentity, parsePrivateKey } = await import(${JSON.stringify(module("identity"))});
      const derive = async (key) => "d".repeat(64);
      const created = await createIdentity(derive);
      const read = await readIdentity(derive);
      parsePrivateKey("nsec1vl029mgpspedva04g90vltkh6fvh240zqtv9k0t9af8935ke9laqsnlfe5");
      console.log(JSON.stringify({ created: created.privateKey, read: read.privateKey }));
    `;
    const { stdout } = await promisify(execFile)(process.execPath, ["--import", preload, "--input-type=module", "-e", script], {
      env: { ...process.env, HOME: home },
    });
    const { created, read } = JSON.parse(stdout);
    assert.match(created, /^[0-9a-f]{64}$/);
    assert.equal(read, created);
  } finally {
    await rm(home, { recursive: true, force: true });
  }
});
test("every identity failure has its own allowlisted code and message", async (t) => {
  const home = await temporaryHome(t);
  const { createIdentity, readSavedKey, classifyIdentityError } = await load();
  const { derive } = recordingDerive();
  const readIdentity = readSavedKey;
  const { identityFailureMessage } = await import(module("messages"));
  const { identityFailure } = await import(module("contracts"));
  const directory = join(home, ".config", "buzz-paseo-setup");

  // A folder that others can open is refused before any key is written.
  await mkdir(directory, { recursive: true, mode: 0o755 });
  await chmod(directory, 0o755);
  await assert.rejects(createIdentity(derive), failure({ code: "unsafe_directory" }));
  await assert.rejects(readIdentity, failure({ code: "unsafe_directory" }));
  await chmod(directory, 0o700);

  // A folder the user cannot write fails at the write stage with its errno.
  if (process.getuid?.() !== 0) {
    await chmod(directory, 0o500);
    await assert.rejects(createIdentity(derive), failure({ code: "storage", stage: "write", errno: "EACCES" }));
    await chmod(directory, 0o700);
  }

  // A damaged key file is reported and never overwritten.
  const keyFile = join(directory, "owner.key");
  await writeFile(keyFile, "not a key", { mode: 0o600 });
  await assert.rejects(readIdentity, failure({ code: "invalid_saved_key" }));
  await assert.rejects(createIdentity(derive, hex(5n)), failure({ code: "invalid_saved_key" }));
  await writeFile(keyFile, "0".repeat(64), { mode: 0o600 });
  await assert.rejects(readIdentity, failure({ code: "invalid_saved_key" }));
  await rm(keyFile);

  // Only allowlisted errnos pass, and an error outside a stage is "unexpected".
  const raw = Object.assign(new Error(`/secret/path ${hex(7n)}`), { code: "EWEIRD" });
  assert.deepEqual(classifyIdentityError(raw, "publish"), { code: "storage", stage: "publish" });
  assert.deepEqual(classifyIdentityError(new TypeError("boom")), { code: "unexpected" });
  assert.deepEqual(classifyIdentityError(Object.assign(new Error("x"), { code: "EPERM" }), "sync"), { code: "storage", stage: "sync", errno: "EPERM" });
  assert.throws(() => identityFailure.parse({ code: "storage", errno: "EWEIRD" }));

  // Messages are fixed copy: distinct per code and free of input.
  const codes = identityFailure.shape.code.options;
  const messages = codes.map((code) => identityFailureMessage({ code }));
  assert.equal(new Set(messages).size, codes.length);
  for (const [index, message] of messages.entries()) assert.ok(message.endsWith(`(code: ${codes[index]})`), message);
  assert.match(identityFailureMessage({ code: "storage", stage: "publish", errno: "EPERM" }), /saving the key file.*\(code: storage\/publish\/EPERM\)$/);
});

// Real packaged CLI against a loopback HTTP relay fixture. No shared relay or
// credentials: the fixture accepts only synthetic profile publication and lookup.
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { execFile } from "node:child_process";
import { createServer } from "node:http";
import { promisify } from "node:util";
import { pathToFileURL } from "node:url";
import { buzz, createAboutRefresher, fetchAbouts } from "./agents-watch.mjs";

const run = promisify(execFile);
export async function testProfileLookup() {
  const keys = ["BUZZ_RELAY_URL", "BUZZ_PRIVATE_KEY", "BUZZ_AUTH_TAG"];
  const saved = Object.fromEntries(keys.map((key) => [key, process.env[key]]));
  const gateway = "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";
  let profile, gatewayQueries = 0, fixtureFailure;
  const server = createServer(async (request, response) => {
    try {
      const chunks = [];
      for await (const chunk of request) chunks.push(chunk);
      const body = Buffer.concat(chunks);
      assert.ok(body.length < 64 * 1024);
      const auth = JSON.parse(Buffer.from(request.headers.authorization?.replace(/^Nostr /, "") ?? "", "base64"));
      assert.equal(auth.kind, 27235);
      assert.match(auth.sig, /^[a-f0-9]{128}$/);
      assert.ok(auth.tags.some(([tag, value]) => tag === "method" && value === "POST"));
      assert.ok(auth.tags.some(([tag, value]) => tag === "payload" && value === createHash("sha256").update(body).digest("hex")));
      const payload = JSON.parse(body);
      response.setHeader("content-type", "application/json");
      if (request.url === "/events") {
        const event = payload.event ?? payload;
        assert.equal(event.kind, 0);
        assert.match(event.sig, /^[a-f0-9]{128}$/);
        assert.equal(event.pubkey, auth.pubkey);
        profile = event;
        response.end(JSON.stringify({ event_id: event.id, accepted: true, message: "" }));
      } else {
        assert.equal(request.url, "/query");
        assert.equal(payload[0].kinds[0], 0);
        if (auth.pubkey === gateway) {
          gatewayQueries++;
          assert.deepEqual(payload[0].authors, [profile.pubkey]);
        }
        response.end(JSON.stringify(profile ? [profile] : []));
      }
    } catch (error) {
      fixtureFailure = error;
      response.writeHead(400).end("invalid synthetic fixture request");
    }
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    process.env.BUZZ_RELAY_URL = `http://127.0.0.1:${server.address().port}`;
    process.env.BUZZ_PRIVATE_KEY = "0".repeat(63) + "1";
    delete process.env.BUZZ_AUTH_TAG;
    await run("buzz", ["users", "set-profile", "--name", "Synthetic planner", "--about", "Plans work.\nChecks acceptance."], {
      env: { ...process.env, BUZZ_PRIVATE_KEY: "0".repeat(63) + "2" }, timeout: 10_000, maxBuffer: 64 * 1024,
    });
    assert.ok(profile);
    let cached = new Map();
    const refresher = createAboutRefresher({
      fetch: (pubkeys) => fetchAbouts(pubkeys, (args) => buzz(args)),
      readCache: async () => cached,
      writeCache: async (next) => { cached = new Map(Object.entries(next.abouts)); },
      log: () => {},
    });
    await refresher.tick([profile.pubkey]);
    if (fixtureFailure) throw fixtureFailure;
    assert.equal(gatewayQueries, 1, "the spawned CLI signs the lookup with the gateway identity");
    assert.equal(cached.get(profile.pubkey), "Plans work. Checks acceptance.");
    console.log("PASS real CLI relay fixture: synthetic signed profile, gateway-signed loopback lookup, sanitized about cache");
  } finally {
    await new Promise((resolve) => server.close(resolve));
    for (const key of keys) {
      if (saved[key] === undefined) delete process.env[key];
      else process.env[key] = saved[key];
    }
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) await testProfileLookup();

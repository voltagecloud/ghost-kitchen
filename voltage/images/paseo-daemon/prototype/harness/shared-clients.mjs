// Stock daemons, fixture relay. Run with PASEO_TEST_PREFIX pointing at a
// stock install. No participant opens a thread before automatic discovery.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { pathToFileURL } from "node:url";
import { routeOf } from "../../channels/shared/thread-view.mjs";

const prefix = process.env.PASEO_TEST_PREFIX;
assert.ok(prefix, "set PASEO_TEST_PREFIX");
const { createHostClient } = await import(pathToFileURL(path.join(prefix, "node_modules/@getpaseo/client/dist/node/index.js")));
const base = await mkdtemp(path.join(tmpdir(), "shared-clients-"));
const port = 11000 + Math.floor(Math.random() * 20000);
const json = async file => JSON.parse(await readFile(file, "utf8"));
const hosts = [];
// Optional web walkthrough. Use the browser only after checking the
// recipient's session and its identity across a client reconnect.
async function walk(state, id, scenario, phone) {
  const { firefox } = await import(pathToFileURL(path.join(process.env.PLAYWRIGHT_PREFIX, "node_modules/playwright-core/index.mjs")));
  const browser = await firefox.launch();
  try {
    const page = await browser.newPage({ viewport: { width: phone ? 390 : 1280, height: 844 }, hasTouch: phone });
    await page.goto(state.url);
    await page.getByText("Allow", { exact: true }).first().click();
    await page.goto(state.url + "h/" + encodeURIComponent(state.serverId) + "/agent/" + encodeURIComponent(id));
    const input = page.locator("textarea:visible,[contenteditable=true]:visible").last();
    await input.click();
    await page.keyboard.type("@");
    const person = page.getByRole("button", { name: "Channel post · Mention Graham", exact: true }).first();
    await person.waitFor();
    // A visible DOM node can be completely covered by the file picker.
    await person.click({ trial: true, timeout: 5000 });
    await mkdir(process.env.SHOOT_OUT, { recursive: true });
    await page.screenshot({
      path: path.join(process.env.SHOOT_OUT, scenario + (phone ? "-phone" : "-desktop") + ".png"),
      mask: [page.getByText(/buzz-agent-/)],
    });
    await page.keyboard.type("Gr");
    if (phone) await person.tap();
    else {
      await person.focus();
      await page.keyboard.press("Enter");
    }
    await page.waitForFunction(el => (el.value ?? el.innerText).trim() === "@Graham", await input.elementHandle());
  } finally {
    await browser.close();
  }
}

async function start(scenario, index) {
  const work = path.join(base, scenario);
  const proc = spawn(process.execPath, [path.join(import.meta.dirname, "start.mjs"), "--stock-manifest", "--no-open", "--scenario", scenario], {
    stdio: ["ignore", "pipe", "inherit"],
    env: { PATH: process.env.PATH, PASEO_PREFIX: prefix, HARNESS_PORT: port + index, HARNESS_WORK: work },
  });
  const host = { proc, exit: once(proc, "exit") };
  hosts.push(host);
  let output = "";
  for await (const data of proc.stdout.iterator({ destroyOnReturn: false })) {
    output += data;
    if (output.includes("Ctrl-C")) break;
  }
  assert.match(output, /Ctrl-C/);
  const state = await json(path.join(work, "state.json"));
  const fixtures = path.join(work, "fixtures", scenario);
  const file = path.join(fixtures, "activity.json");
  const activity = await json(file);
  const [channel] = activity.channels;
  // The three members share Graham's root. No inbox or direct mention
  // can explain its discovery. The fourth home has no workspace access.
  channel.quiet = [];
  channel.roles = {};
  channel.threads[0].participants = channel.threads[0].participants.filter(p => p.name !== "Priya");
  if (index === 3) activity.channels = [];
  else if (index) channel.directory = "@" + channel.channel;
  const cwd = path.join(work, "home/workspaces", channel.directory);
  await mkdir(cwd, { recursive: true });
  const withoutMentions = data => JSON.stringify(data).replace(/@(Taylor|Morgan)\b/g, "$1");
  await writeFile(file, withoutMentions(activity));
  const items = path.join(fixtures, "thread-items.json");
  await writeFile(items, withoutMentions(await json(items)));
  await writeFile(path.join(fixtures, "inbox.json"), '{"items":[]}');
  const connect = async () => {
    const client = createHostClient("127.0.0.1:" + state.port, { clientId: "team-" + index, clientType: "cli" });
    await client.connect();
    const sub = client.observePluginRpc("buzz-channels", "channels.activity", {});
    await sub.ready;
    return client;
  };
  const watch = path.join(state.home, "buzz-thread-watch.json");
  const client = await connect();
  for (let attempt = 0; ; attempt++) {
    assert.ok(attempt < 120, "watch did not finish for " + scenario);
    const saved = await json(watch).catch(error => {
      if (error.code !== "ENOENT") throw error;
    });
    if (saved && (index === 3 ? !Object.keys(saved.channels).length :
      saved.channels[state.channel] && !Object.keys(saved.channels[state.channel].work).length)) break;
    await sleep(500);
  }
  const check = async client => {
    const { entries } = await client.fetchAgents();
    assert.equal(entries.length, index === 3 ? 0 : 1);
    if (index === 3) return;
    const [{ agent }] = entries;
    assert.equal(agent.cwd, cwd);
    assert.equal(agent.provider, "buzz-threads");
    const timeline = await client.fetchAgentTimeline(agent.id);
    assert.deepEqual(routeOf(timeline.agent.metadata), { channel: state.channel, root: state.root });
    return agent.id;
  };
  const id = await check(client).finally(() => client.close());
  const reconnected = await connect();
  assert.equal(await check(reconnected).finally(() => reconnected.close()), id);
  if (id && process.env.SHOOT_OUT) await walk(state, id, scenario, index === 1);
  assert.doesNotMatch(await readFile(path.join(work, "buzz-calls.log"), "utf8"), /acp-prompt/);
  console.log(scenario, id ? "one session in " + channel.directory : "no session");
}
const timer = setTimeout(() => { for (const h of hosts) h.proc.kill(); }, 210000);
try {
  await Promise.all(["graham", "taylor", "morgan", "guest"].map(start));
} finally {
  clearTimeout(timer);
  for (const h of hosts) h.proc.kill();
  const exits = await Promise.all(hosts.map(h => h.exit));
  if (exits.every(([code]) => code === 0)) await rm(base, { recursive: true });
  else throw new Error("Harness shutdown failed in " + base);
}

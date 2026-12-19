#!/usr/bin/env node
// Walk a running harness scenario in the stock Paseo web UI and save
// screenshots (and, with --video, a recording) of each step.
//
//   node start.mjs --scenario taylor          # in another shell
//   node walk.mjs --name taylor --steps pill,scrolled,popover,keyboard,tabs,mention
//
// Options:
//   --name <prefix>        file name prefix (default: the scenario)
//   --steps <a,b,...>      pill, scrolled, popover, goals, sharing, reply, keyboard, tabs, pause, quiet-resume, mention, demotion
//   --viewports <a,b>      phone, desktop (default both)
//   --themes <a,b>         light, dark (default both)
//   --video                record a .webm per viewport and theme
//
// "keyboard" is simulated: browsers cannot open a phone's soft keyboard, so
// the step focuses the composer and shrinks the viewport by a keyboard's
// height (about 300 px on a 390x844 phone).
import { mkdir, readFile, rename, unlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { pathToFileURL } from "node:url";

const arg = (name, fallback) => (process.argv.includes(name) ? process.argv[process.argv.indexOf(name) + 1] : fallback);
const pwPrefix = process.env.PLAYWRIGHT_PREFIX ?? "/home/agent/pw";
const { chromium, firefox } = await import(pathToFileURL(path.join(pwPrefix, "node_modules/playwright/index.mjs")).href);
const work = process.env.HARNESS_WORK ?? path.join(tmpdir(), "buzz-nsc-harness");
const out = process.env.SHOOT_OUT ?? "/home/agent/nsc-evidence";
const state = JSON.parse(await readFile(path.join(work, "state.json"), "utf8"));
const name = arg("--name", state.scenario ?? "harness");
const steps = arg("--steps", "pill,popover").split(",");
const viewports = arg("--viewports", "phone,desktop").split(",");
const themes = arg("--themes", "light,dark").split(",");
const video = process.argv.includes("--video");
await mkdir(out, { recursive: true });

const SIZES = { desktop: { width: 1280, height: 800 }, phone: { width: 390, height: 844 } };
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

const useFirefox = process.argv.includes("--firefox");
const browser = useFirefox ? await firefox.launch() : await chromium.launch({ chromiumSandbox: true });
try {
  for (const theme of themes) {
    for (const viewportName of viewports) {
      const viewport = SIZES[viewportName];
      const phone = viewportName === "phone";
      const context = await browser.newContext({
        viewport, colorScheme: theme, deviceScaleFactor: 2, ...(phone ? { isMobile: !useFirefox, hasTouch: true } : {}),
        ...(video ? { recordVideo: { dir: path.join(out, "video-tmp"), size: viewport } } : {}),
      });
      const page = await context.newPage();
      // Serve a different stock app on the daemon origin. Leave RPCs and plugin bundles alone.
      if (process.env.APP_PREFIX) {
        const web = path.join(process.env.APP_PREFIX, "node_modules/@getpaseo/server/dist/server/web-ui");
        const index = await readFile(path.join(web, "index.html"), "utf8");
        await page.route(state.url + "**", async (route) => {
          const url = new URL(route.request().url());
          if (route.request().isNavigationRequest()) {
            const response = await route.fetch();
            const bootstrap = (await response.text()).match(/<script>window\.__PASEO_INITIAL_DAEMON_CONNECTION__=[^<]+<\/script>/)?.[0];
            if (!bootstrap || !index.includes("</head>")) throw new Error("Missing Paseo host bootstrap or app head");
            return route.fulfill({ contentType: "text/html", body: index.replace("</head>", () => bootstrap + "</head>") });
          }
          if (/^\/(assets|_expo)\//.test(url.pathname)) return route.fulfill({ path: path.join(web, url.pathname) });
          return route.continue();
        });
      }
      page.on("pageerror", (error) => console.error(`page error: ${error.message}`));
      const tag = `${name}-${viewportName}-${theme}`;
      const shot = async (step) => {
        await page.mouse.move(viewport.width - 2, 2);
        await sleep(800);
        const file = path.join(out, `${tag}-${step}.png`);
        await page.screenshot({ path: file });
        console.log(`walk: ${file}`);
      };
      const press = async (locator) => { await locator.first().scrollIntoViewIfNeeded(); await (phone ? locator.first().tap() : locator.first().click()); };
      const openSession = async () => {
        await page.goto(state.sessionUrl);
        await page.getByText(/In this thread/).first().waitFor({ timeout: 30_000 });
        await sleep(2000);
      };
      // A fresh browser asks once before it runs the plugin's client bundle.
      await page.goto(state.url);
      const allow = page.getByText("Allow", { exact: true });
      await allow.waitFor({ timeout: 30_000 });
      await allow.click();
      await sleep(1000);

      const pill = () => page.getByRole("button", { name: /^In this thread:/ }).first();
      const pillLabel = async () => (await pill().getAttribute("aria-label")) ?? "";
      const openPopover = async () => { await press(pill()); await page.getByTestId("buzz-thread-roster").first().waitFor({ timeout: 15_000 }); await sleep(600); };
      // Escape closes the desktop popover; the phone bottom sheet closes on a tap of its backdrop.
      const closePopover = async () => {
        await page.keyboard.press("Escape"); await sleep(600);
        if (await page.getByTestId("buzz-thread-roster").first().isVisible().catch(() => false)) { await page.mouse.click(page.viewportSize().width / 2, 40); await sleep(800); }
      };
      const waitPill = async (pattern, timeout) => {
        const deadline = Date.now() + timeout;
        while (!pattern.test(await pillLabel())) {
          if (Date.now() > deadline) throw new Error(`pill never matched ${pattern}: ${await pillLabel()}`);
          await sleep(1000);
        }
      };
      const openTab = async (session) => {
        await page.goto(session.url);
        await pill().waitFor({ timeout: 30_000 });
        await sleep(2000);
      };
      const [active, quiet] = state.sessions;
      for (const step of steps) {
        if (step === "mention") {
          // The decision shortcut opens a lone thread directly. Exercise the full inbox here.
          await page.goto(`${state.url}h/${encodeURIComponent(state.serverId)}/plugin/buzz-channels/surface/inbox`);
          await page.getByText("Open thread").first().waitFor({ timeout: 30_000 });
          await sleep(1500);
          await shot("mention-inbox");
          await press(page.getByRole("button", { name: /^Open thread/ }));
          await pill().waitFor({ timeout: 60_000 });
          await sleep(2000);
          await shot("mention-opened");
          await openPopover();
          await shot("mention-popover");
          await closePopover();
          continue;
        }
        if (step === "demotion") {
          // Change only the fake CLI roster, without navigating or refreshing
          // the activity feed. Check both the active and paused tabs.
          for (const [tab, action] of [[active, "Pause all"], [quiet, "Resume"]]) {
            await openTab(tab);
            await openPopover();
            const controls = page.getByRole("button", { name: /^(Pause all agents|Resume the agents|Reply to )/ });
            await page.getByRole("button", { name: new RegExp("^" + action) }).first().waitFor({ timeout: 10_000 });
            if (tab === active) await page.getByRole("button", { name: /^Reply to / }).first().waitFor({ timeout: 10_000 });
            const tabName = tab === active ? "active" : "paused";
            await shot(tabName + "-member");
            await closePopover();
            const override = path.join(work, "viewer-guest");
            await writeFile(override, "", { flag: "wx" });
            try {
              await openPopover();
              await page.getByText(/Guests can't pause or resume/).first().waitFor({ timeout: 10_000 });
              if (await controls.count()) throw new Error("Posting controls survived guest demotion");
              await shot(tabName + "-demoted");
              await closePopover();
            } finally {
              await unlink(override);
            }
          }
        } else if (step === "pill") {
          await openTab(active);
          await shot("pill");
        } else if (step === "scrolled") {
          await openTab(active);
          await page.mouse.move(viewport.width / 2 + (phone ? 0 : 150), viewport.height / 3);
          for (let n = 0; n < 6; n++) { await page.mouse.wheel(0, -900); await sleep(120); }
          await shot("scrolled-up");
        } else if (step === "goals") {
          await openTab(active);
          await waitPill(/Your decision/, 30000);
          await shot("decision");
          await openPopover();
          const roster = page.getByTestId("buzz-thread-roster").first();
          await roster.getByText("Prepare the sample release", { exact: true }).waitFor();
          await roster.getByTestId("buzz-linked-goal-open").waitFor();
          await shot("goal");
          await roster.getByText(/Release notes merged/).first().scrollIntoViewIfNeeded();
          await shot("outcome");
          await closePopover();
        } else if (step === "popover") {
          await openTab(active);
          await openPopover();
          await shot("popover");
          await closePopover();
        } else if (step === "sharing") {
          await openTab(active);
          await openPopover();
          const roster = page.getByTestId("buzz-thread-roster").first();
          const copy = state.scenario === "morgan"
            ? ["Your agent shares no progress summaries.", "Taylor shares progress summaries. Tool calls stay private."]
            : ["Your agent shares progress summaries with teammates.", "Morgan keeps activity private. Only replies are shared."];
          for (const line of copy) await roster.getByText(line, { exact: true }).first().waitFor({ timeout: 10_000 });
          if (/you see (its )?tool calls/i.test(await roster.innerText())) throw new Error("Roster promises tool rows");
          await closePopover();
        } else if (step === "reply") {
          await openTab(active);
          await openPopover();
          await press(page.getByRole("button", { name: /^Reply to / }));
          await sleep(800);
          await shot("reply");
        } else if (step === "keyboard") {
          await openTab(active);
          await press(page.getByRole("textbox").last());
          await page.keyboard.type("Shipping behind the flag");
          await page.setViewportSize({ width: viewport.width, height: viewport.height - (phone ? 300 : 0) });
          await sleep(1000);
          await shot("keyboard");
          await page.setViewportSize(viewport);
        } else if (step === "tabs") {
          await openTab(active);
          await openTab(quiet);
          await shot("tab-quiet");
          await openPopover();
          await shot("tab-quiet-popover");
          await closePopover();
          await openTab(active);
          await shot("tab-active");
        } else if (step === "pause") {
          await openTab(active);
          await openPopover();
          await press(page.getByRole("button", { name: "Pause all agents in this thread" }));
          await sleep(500);
          await shot("pause-confirm");
          await press(page.getByRole("button", { name: "Pause all agents now" }));
          await page.getByText(/Pause sent/).first().waitFor({ timeout: 15_000 });
          await shot("pause-pending");
          await closePopover();
          await shot("pause-pending-pill");
          // The fake relay carries the control after HARNESS_CONTROL_LAG_SECS; the server re-reads at once, then each minute.
          await waitPill(/paused by you/i, 120_000);
          await shot("paused-pill");
          await openPopover();
          await shot("paused-popover");
          await closePopover();
        } else if (step === "quiet-resume") {
          await openTab(quiet);
          await openPopover();
          await press(page.getByRole("button", { name: "Resume the agents in this thread" }));
          await page.getByText(/Resume sent/).first().waitFor({ timeout: 15_000 });
          await shot("quiet-resume-pending");
          await closePopover();
          if (process.argv.includes("--check-lag")) {
            await sleep(10_000);
            if (!/Resume sent/.test(await pillLabel())) throw new Error("Expected pending Resume during relay lag");
            await shot("quiet-resume-lag");
          }
          // Done only when the resume is verified: neither in flight nor not confirmed.
          await waitPill(/^In this thread: \d+ (?:person|people|working|waiting|for you)/, 90_000);
          await shot("quiet-resume-done");
          await openPopover();
          await shot("quiet-resume-popover");
          await closePopover();
        } else {
          throw new Error(`unknown step ${step}`);
        }
      }
      const recording = page.video();
      await context.close();
      if (recording) {
        const file = path.join(out, `${tag}.webm`);
        await rename(await recording.path(), file);
        console.log(`walk: ${file}`);
      }
    }
  }
} finally {
  await browser.close();
}

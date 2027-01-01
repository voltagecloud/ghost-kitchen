#!/usr/bin/env node
// Run from frontend-turbo after scripts/dev-setup.sh. Only serve a fixed
// response on loopback. Never read app credentials or change the trust store.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const https = require('node:https');
const { once } = require('node:events');

const BUNDLED_BROWSERS_PATH = '/opt/playwright-browsers';
// Pin the trusted bundled Playwright runtime to its root-owned pre-installed
// browsers before Playwright loads and caches its registry, even if the shell
// left PLAYWRIGHT_BROWSERS_PATH unset or spoofed.
process.env.PLAYWRIGHT_BROWSERS_PATH = BUNDLED_BROWSERS_PATH;
const { chromium } = require('/opt/playwright/node_modules/playwright');

async function check() {
  assert.notEqual(process.getuid(), 0, 'run as the session user');
  assert.notEqual(process.env.PLAYWRIGHT_NO_SANDBOX, '1', 'sandbox disabled by environment');
  assert.ok(
    chromium.executablePath().startsWith(`${BUNDLED_BROWSERS_PATH}/`),
    `bundled Chromium must resolve under ${BUNDLED_BROWSERS_PATH}`
  );
  const [, , dir = 'packages/web/.etc', screenshot] = process.argv;
  const server = https.createServer({
    cert: fs.readFileSync(`${dir}/localhost.crt`),
    key: fs.readFileSync(`${dir}/localhost.key`),
  }, (_, response) => {
    response.writeHead(200, { 'Content-Type': 'text/html' });
    response.end('<title>Trusted localhost</title><h1>Walkthrough check</h1>');
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  try {
    // Full Chromium exposes chrome://sandbox. Also exercise the default
    // headless shell used by the frontend, which lacks that diagnostic page.
    for (const channel of ['chromium', undefined]) {
      const browser = await chromium.launch({ channel, chromiumSandbox: true });
      try {
        const page = await browser.newPage({ ignoreHTTPSErrors: false });
        if (channel) {
          await page.goto('chrome://sandbox');
          const status = await page.locator('body').innerText();
          assert.match(status, /Layer 1 Sandbox\s+Namespace/);
          assert.match(status, /PID namespaces\s+Yes/);
          assert.match(status, /Network namespaces\s+Yes/);
          assert.match(status, /Seccomp-BPF sandbox\s+Yes/);
        }
        await page.goto(`https://localhost:${server.address().port}/`);
        assert.equal(await page.title(), 'Trusted localhost');
        if (!channel && screenshot) await page.screenshot({ path: screenshot });
      } finally {
        await browser.close();
      }
    }
  } finally {
    server.close();
  }
  console.log('PASS: sandboxed Chromium and headless shell trust localhost');
}

check().catch(error => {
  console.error(error);
  process.exitCode = 1;
});

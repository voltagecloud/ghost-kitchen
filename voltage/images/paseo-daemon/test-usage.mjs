import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { createHostedUsageSource, quotaReport, readRateLimits } from "./usage/server/usage.mjs";

const env = { HOME: "/synthetic/home", CODEX_ACCESS_TOKEN: "at-synthetic-only" };
const launch = { command: "codex", args: [], env };
const scope = { kind: "global", launch };
const snapshot = { rateLimits: { primary: { usedPercent: 25, windowDurationMins: 300, resetsAt: 1800000000 }, credits: { balance: "12.5" } } };
const expected = { status: "available", windows: [{ id: "codex:primary", label: "Session", summary: true, usedPct: 25, remainingPct: 75, durationSeconds: 18000, resetsAt: "2027-01-15T08:00:00.000Z" }], balances: [{ id: "codex:credits", label: "codex credits", unit: "credits", remaining: 12.5 }] };
assert.deepEqual(quotaReport(snapshot), expected);
for (const result of [null, {}, { rateLimits: {} }, { rateLimits: { primary: { usedPercent: null }, credits: { balance: "" } } }]) {
  assert.equal(quotaReport(result).status, "unavailable");
}
assert.equal(quotaReport({ rateLimits: { primary: { usedPercent: 0 } } }).windows[0].usedPct, 0);
assert.equal(quotaReport({ rateLimits: { primary: { usedPercent: 101, resetsAt: 1e99 } } }).windows[0].resetsAt, null);
assert.equal(quotaReport({ rateLimitsByLimitId: { a: snapshot.rateLimits, b: snapshot.rateLimits } }).windows.length, 2);
const source = createHostedUsageSource({ env, epoch: "fixture", read: async () => snapshot });
const accounts = await source.discover(scope);
assert.deepEqual(accounts, [{ key: "hosted-codex-fixture", label: "ChatGPT · Profile", harness: "Codex", provider: "codex", input: { account: "hosted-codex-fixture" } }]);
assert.equal(JSON.stringify(accounts).includes(env.CODEX_ACCESS_TOKEN), false);
assert.deepEqual(await source.fetch(accounts[0].input), expected);
for (const bad of [
  { kind: "session", provider: "claude", launch },
  { kind: "session", provider: "buzz-worker", launch },
  { kind: "global" },
  { kind: "global", launch: { ...launch, command: "wrapper" } },
  { kind: "global", launch: { ...launch, args: ["--profile", "other"] } },
  ...[{ CODEX_ACCESS_TOKEN: "at-other" }, { CODEX_HOME: "/other" }, { HOME: "/other" }, { OPENAI_BASE_URL: "https://synthetic.invalid" }, { CODEX_API_KEY: "synthetic" }].map(change => ({ kind: "global", launch: { ...launch, env: { ...env, ...change } } })),
]) assert.deepEqual(await source.discover(bad), []);
assert.equal((await source.discover({ kind: "session", provider: "codex", launch })).length, 1);
assert.deepEqual(await createHostedUsageSource({ env: {} }).discover(scope), []);
assert.equal((await source.fetch({ account: "other-host" })).status, "unavailable");
const failed = createHostedUsageSource({ env, epoch: "fixture", read: async () => { throw Error("PRIVATE_FIXTURE_ERROR"); } });
const failure = await failed.fetch(accounts[0].input);
assert.equal(failure.status, "error");
assert.equal(JSON.stringify(failure).includes("PRIVATE_FIXTURE_ERROR"), false);

// A hosted work account session reports its own quota: discovery binds the
// exact account launcher; each fetch reads that account's current token.
{
  const { createHostedClaudeUsageSource } = await import("./usage/server/claude.mjs");
  const { LAUNCHER, NODE } = await import("./usage/server/work-accounts.mjs");
  const codexId = `wa_${"c".repeat(26)}`, claudeId = `wa_${"d".repeat(26)}`;
  let accounts = [
    { id: codexId, provider: "codex", alias: "Work\u202e GPT", token: "at-work-codex-token" },
    { id: claudeId, provider: "claude", alias: "Work Claude", token: "sk-ant-oat01-work-claude-token" },
  ];
  const readAccounts = async () => accounts;
  // The daemon blanks both profile tokens in an account provider's environment.
  const sessionEnv = { HOME: env.HOME, CODEX_ACCESS_TOKEN: "", CLAUDE_CODE_OAUTH_TOKEN: "" };
  const accountLaunch = (id, provider) => ({ command: NODE, args: [LAUNCHER, id, provider], env: sessionEnv });
  const seen = [];
  const work = createHostedUsageSource({ env: { HOME: env.HOME }, epoch: "fixture", readAccounts, read: async ({ env: child }) => { seen.push(child.CODEX_ACCESS_TOKEN); return snapshot; } });
  const [found] = await work.discover({ kind: "session", provider: "codex", launch: accountLaunch(codexId, "codex") });
  assert.deepEqual(found, { key: `work-${codexId}-fixture`, label: "ChatGPT · Work · Work GPT · cccccc", harness: "Codex", provider: "codex", input: { account: `work-${codexId}-fixture` } });
  assert.deepEqual(await work.fetch(found.input), expected);
  accounts = [{ ...accounts[0], token: "at-rotated-codex-token" }, accounts[1]];
  await work.fetch(found.input);
  assert.deepEqual(seen, ["at-work-codex-token", "at-rotated-codex-token"], "each fetch uses the account's current token");
  for (const bad of [
    { kind: "session", provider: "claude", launch: accountLaunch(codexId, "codex") },
    { kind: "session", provider: "codex", launch: accountLaunch(claudeId, "codex") },
    { kind: "session", provider: "codex", launch: accountLaunch(codexId, "claude") },
    { kind: "session", provider: "codex", launch: { ...accountLaunch(codexId, "codex"), args: [LAUNCHER, codexId, "codex", "extra"] } },
    { kind: "session", provider: "codex", launch: { ...accountLaunch(codexId, "codex"), command: "node" } },
    { kind: "session", provider: "codex", launch: { ...accountLaunch(codexId, "codex"), env: { ...sessionEnv, OPENAI_BASE_URL: "https://synthetic.invalid" } } },
    { kind: "session", provider: "codex", launch: { ...accountLaunch(codexId, "codex"), env: { ...sessionEnv, HOME: "/other" } } },
  ]) assert.deepEqual(await work.discover(bad), []);
  accounts = [accounts[1]];
  assert.equal((await work.fetch(found.input)).status, "unavailable", "a removed account reports nothing");
  assert.deepEqual(await work.discover({ kind: "session", provider: "codex", launch: accountLaunch(codexId, "codex") }), []);
  const broken = createHostedUsageSource({ env: { HOME: env.HOME }, epoch: "fixture", readAccounts: async () => { throw Error("PRIVATE_FIXTURE_ERROR"); }, read: async () => snapshot });
  assert.equal(JSON.stringify(await broken.fetch(found.input)).includes("PRIVATE"), false);

  const tokens = [];
  const claudeWork = createHostedClaudeUsageSource({ env: { HOME: env.HOME }, epoch: "fixture", readAccounts,
    read: async ({ token }) => { tokens.push(token); return { status: "available", windows: [], balances: [] }; } });
  const [claudeFound] = await claudeWork.discover({ kind: "session", provider: "claude", launch: accountLaunch(claudeId, "claude") });
  assert.equal(claudeFound.key, `work-${claudeId}-fixture`);
  assert.equal(claudeFound.label, "Claude · Work · Work Claude · dddddd");
  assert.equal(JSON.stringify([found, claudeFound]).includes("token"), false, "no token in a discovered account");
  assert.equal((await claudeWork.fetch(claudeFound.input)).status, "available");
  assert.deepEqual(tokens, ["sk-ant-oat01-work-claude-token"]);
  assert.deepEqual(await claudeWork.discover({ kind: "session", provider: "claude", launch: accountLaunch(codexId, "claude") }), []);
  assert.deepEqual(await claudeWork.discover({ kind: "session", provider: "claude", launch: { ...accountLaunch(claudeId, "claude"), env: { ...sessionEnv, ANTHROPIC_BASE_URL: "https://synthetic.invalid" } } }), []);
  accounts = [];
  assert.equal((await claudeWork.fetch(claudeFound.input)).status, "unavailable");
  console.log("PASS hosted work account usage discovery and per-fetch token");
}

// Real child process and pipes, with synthetic supported-protocol responses.
const childEnv = { ...env, CODEX_HOME: "/synthetic/codex", PATH: "/usr/bin", LANG: "C.UTF-8", LC_ALL: "C", TZ: "UTC", TMPDIR: "/tmp" };
const sentinels = Object.fromEntries(["CLAUDE_CODE_OAUTH_TOKEN", "ANTHROPIC_API_KEY", "GH_TOKEN", "GITHUB_TOKEN", "GIT_ASKPASS", "BUZZ_PRIVATE_KEY", "BUZZ_AUTH_TAG", "PASEO_PASSWORD", "PASEO_DAEMON_KEYPAIR", "OPENAI_API_KEY", "CODEX_API_KEY", "OPENAI_BASE_URL", "NODE_OPTIONS", "LD_PRELOAD", "UNRELATED_SECRET"].map(key => [key, "synthetic-excluded"]));
const run = (mode) => readRateLimits({ env: { ...childEnv, ...sentinels }, timeoutMs: 2000, spawnProcess(command, args, options) {
  assert.equal(command, "/usr/local/bin/codex");
  assert.deepEqual(args, ["app-server"]);
  assert.deepEqual(options.env, childEnv, "only existing Codex login and explicit nonsecret settings");
  return spawn(process.execPath, ["--input-type=module", "-e", `
    import readline from 'node:readline';
    const mode = ${JSON.stringify(mode)};
    const expectedEnv = ${JSON.stringify(childEnv)};
    if (Object.keys(process.env).length !== Object.keys(expectedEnv).length || Object.entries(expectedEnv).some(([key, value]) => process.env[key] !== value)) process.exit(9);
    readline.createInterface({ input: process.stdin }).on('line', line => {
      const m = JSON.parse(line);
      if (mode === 'timeout') return;
      if (mode === 'exit') process.exit(0);
      if (mode === 'null') { console.log('null'); return; }
      if (mode === 'invalid') { console.log('invalid'); return; }
      if (m.id === 1) console.log(JSON.stringify({id:1,result:{}}));
      if (m.id === 2 && m.params?.excludeResetCreditDetails !== true) process.exit(8);
      if (m.id === 2) console.log(JSON.stringify(mode === 'error' ? {id:2,error:{message:'PRIVATE_FIXTURE_ERROR'}} : {id:2,result:${JSON.stringify(snapshot)}}));
    });
  `], options);
} });
assert.deepEqual(await run("ok"), snapshot);
for (const mode of ["timeout", "exit", "invalid", "null", "error"]) await assert.rejects(run(mode), error => !error.message.includes("PRIVATE_FIXTURE_ERROR"));
console.log("hosted usage: quota parsing, provider/account isolation, empty/error cases and bounded app-server protocol passed");

// Top-level and per-limit snapshots coexist; missing data is never numeric zero.
for (const balance of ['0','12.5']) {
  const report = quotaReport({rateLimits:{credits:{balance}},rateLimitsByLimitId:{codex:{primary:{usedPercent:10}}}});
  assert.equal(report.balances[0].remaining, Number(balance));
  assert.equal(report.windows.length,1);
}
for (const credits of [{hasCredits:true},{hasCredits:false},{unlimited:true}]) {
  const report = quotaReport({rateLimits:{credits},rateLimitsByLimitId:{}});
  assert.equal(report.status,'available'); assert.equal(report.balances.length,0);
  assert.equal(report.details.length,1);
}
assert.equal(quotaReport({rateLimitsByLimitId:{a:{credits:{balance:'0'}}}}).balances[0].remaining,0);
assert.equal(quotaReport({rateLimits:{credits:{balance:null}},rateLimitsByLimitId:{}}).status,'unavailable');
assert.equal(quotaReport({rateLimits:{individualLimit:{used:'10',limit:'100',remainingPercent:90}}}).balances.length,0);

const {createHostedClaudeUsageSource,readClaudeUsage} = await import('./usage/server/claude.mjs');
const both = {...env,CLAUDE_CODE_OAUTH_TOKEN:'synthetic-claude'};
const claudeLaunch = {command:'claude',args:[],env:both};
const claude = createHostedClaudeUsageSource({env:both,epoch:'fixture',read:options=>readClaudeUsage({...options,fetchApi:async (url,init)=>{
  assert.equal(url,'https://api.anthropic.com/api/oauth/usage');
  assert.equal(init.headers.Authorization,'Bearer synthetic-claude');
  assert.equal(init.redirect,'error');
  assert.equal(JSON.stringify(init).includes(env.CODEX_ACCESS_TOKEN),false);
  return Response.json({five_hour:{utilization:0},seven_day:{utilization:75}});
}})});
const ca = await claude.discover({kind:'global',launch:claudeLaunch});
assert.equal(ca.length,1); assert.equal((await claude.fetch(ca[0].input)).windows.length,2);
assert.equal((await createHostedUsageSource({env:both}).discover({kind:'global',launch:{...launch,env:both}})).length,1);
for (const bad of [launch,{...claudeLaunch,args:['--bare']},{...claudeLaunch,env:{...both,CLAUDE_CODE_OAUTH_TOKEN:'other'}},{...claudeLaunch,env:{...both,ANTHROPIC_BASE_URL:'https://other.invalid'}}]) assert.deepEqual(await claude.discover({kind:'global',launch:bad}),[]);
assert.deepEqual(await claude.discover({kind:'session',provider:'codex',launch:claudeLaunch}),[]);
assert.equal((await claude.fetch({account:'hosted-codex-fixture'})).status,'unavailable');
for (const status of [401,403]) {
  const report=await readClaudeUsage({token:'synthetic',fetchApi:async()=>new Response('PRIVATE',{status})});
  if (status === 403) { assert.equal(report.problem.kind,'no_quota'); assert.match(report.problem.detail,/403.*user:profile/); }
  else { assert.equal(report.problem.kind,'rejected'); assert.equal(report.problem.status,401); assert.equal(report.problem.refreshedBy,'claude'); }
}
assert.equal((await readClaudeUsage({token:'synthetic',fetchApi:async()=>Response.json({})})).status,'unavailable');
assert.match((await readClaudeUsage({token:'synthetic',fetchApi:async()=>new Response('x'.repeat(1024*1024+1))})).error,/could not be read/);
const failureSource=createHostedClaudeUsageSource({env:both,epoch:'fixture',read:async()=>{throw Error('PRIVATE');}});
assert.equal(JSON.stringify(await failureSource.fetch(ca[0].input)).includes('PRIVATE'),false);
console.log('PASS hosted Claude OAuth success/denial/empty, bounded body, both providers and credit placement');

assert.equal(quotaReport({rateLimits:{individualLimit:{remainingPercent:90,resetsAt:null}}}).windows[0].resetsAt,null);

for (const balance of ['0','12.5']) {
  const report=quotaReport({rateLimits:{credits:{balance,hasCredits:true}},rateLimitsByLimitId:{codex:{credits:{balance:null,hasCredits:false}}}});
  assert.equal(report.balances[0].remaining,Number(balance));
  assert.equal(report.details,undefined);
}
const {claudeReport}=await import('./usage/server/claude.mjs');
assert.equal(claudeReport({five_hour:{utilization:0,resets_at:0}}).windows[0].resetsAt,null);

// Display one measured balance, including zero, without a duplicate availability row.
for (const balance of [0, '0', 12.5, '12.5']) {
  const report = quotaReport({rateLimits:{credits:{balance,hasCredits:true,unlimited:true}}});
  assert.equal(report.balances[0].remaining,Number(balance));
  assert.equal(report.details,undefined);
}
for (const [credits,value] of [[{hasCredits:true},'Available'],[{unlimited:true},'Unlimited']]) {
  const report=quotaReport({rateLimits:{credits}});
  assert.equal(report.balances.length,0); assert.equal(report.details[0].value,value);
}
assert.equal(quotaReport({rateLimits:{individualLimit:{limit:'unlimited',remainingPercent:100}}}).status,'unavailable');
assert.equal(quotaReport({rateLimits:{individualLimit:{limit:'100',remainingPercent:100}}}).windows[0].remainingPct,100);
console.log('PASS numeric balance display, availability-only details and unlimited spend cap');

// Codex 0.169.0 GetAccountRateLimitsResponse shape (from `codex app-server generate-ts`),
// synthetic values: weekly window used up, no credit balance, two usage limit resets.
const codex169 = (credits) => {
  const bucket = { limitId: "codex", limitName: null, normalModelSlug: null,
    primary: { usedPercent: 12, windowDurationMins: 300, resetsAt: 1800000000 },
    secondary: { usedPercent: 100, windowDurationMins: 10080, resetsAt: 1800100000 },
    credits, individualLimit: null, spendControlReached: false, planType: "plus", rateLimitReachedType: "rate_limit_reached" };
  return { ordinaryUsageAllowed: false, rateLimits: bucket, rateLimitsByLimitId: { codex: bucket },
    rateLimitResetCredits: { availableCount: 2, credits: null }, accountId: "synthetic-account", rateLimitUpsell: null };
};
{
  const report = quotaReport(codex169({ hasCredits: false, unlimited: false, balance: null }));
  assert.deepEqual(report.windows.map(w => [w.label, w.usedPct]), [["Session", 12], ["Weekly", 100]]);
  assert.deepEqual(report.balances, []);
  assert.deepEqual(report.details, [
    { id: "codex:credit-availability", label: "codex credits", value: "None" },
    { id: "codex:limit-reached", label: "codex limit", value: "Usage limit reached" },
    { id: "usage-limit-resets", label: "Usage limit resets", value: "2 available" },
  ]);
  const paid = quotaReport(codex169({ hasCredits: true, unlimited: false, balance: "250" }));
  assert.deepEqual(paid.balances, [{ id: "codex:credits", label: "codex credits", unit: "credits", remaining: 250 }]);
  assert.equal(paid.details.some(d => d.id === "codex:credit-availability"), false);
  assert.equal(JSON.stringify(paid).includes("synthetic-account"), false);
}
for (const [availableCount, value] of [[0, "0 available"], ["3", "3 available"]]) {
  assert.equal(quotaReport({ rateLimitResetCredits: { availableCount } }).details[0].value, value);
}
for (const availableCount of [null, -1, 1.5, "x", "1e3"]) {
  assert.equal(quotaReport({ rateLimitResetCredits: { availableCount } }).status, "unavailable");
}
assert.equal(quotaReport({ rateLimits: { rateLimitReachedType: "future_value", primary: { usedPercent: 1 } } }).details, undefined);
console.log("PASS Codex 0.169.0 shape: credit balance, usage limit resets and limit reason");

// Each Claude failure class has its own fixed message; no upstream text reaches the client.
{
  const at = Date.parse("2027-01-01T00:00:00Z"), now = () => at;
  const claudeWith = (response) => readClaudeUsage({ token: "synthetic", now, fetchApi: async () => typeof response === "function" ? response() : response });
  const limited = await claudeWith(new Response("PRIVATE", { status: 429 }));
  assert.equal(limited.status, "error"); assert.match(limited.error, /rate limited/);
  assert.equal(limited.retryAt, new Date(at + 300000).toISOString(), "a 429 without Retry-After waits five minutes");
  assert.equal((await claudeWith(new Response("", { status: 429, headers: { "retry-after": "900" } }))).retryAt, new Date(at + 900000).toISOString());
  const waitFor = async header => (await claudeWith(new Response("", { status: 429, headers: { "retry-after": header } }))).retryAt;
  const dayMs = 86400000;
  assert.equal(await waitFor("3600"), new Date(at + 3600000).toISOString(), "an hour is honored");
  assert.equal(await waitFor("86400"), new Date(at + dayMs).toISOString(), "exactly a day is honored");
  assert.equal(await waitFor("99999"), new Date(at + dayMs).toISOString(), "longer than a day is capped at 24h");
  for (const huge of ["1e12", "99999999999999999", String(Number.MAX_SAFE_INTEGER)]) {
    assert.equal(await waitFor(huge), new Date(at + dayMs).toISOString(), "a huge delay is capped: " + huge);
  }
  assert.equal(await waitFor(new Date(at + 400 * dayMs).toUTCString()), new Date(at + dayMs).toISOString(), "a far-future date is capped");
  assert.equal(await waitFor(new Date(at + 600000).toUTCString()), new Date(at + 600000).toISOString(), "a near date is honored");
  assert.equal(await waitFor("30"), new Date(at + 300000).toISOString(), "a short delay keeps the five minute floor");
  assert.equal(await waitFor("-5"), new Date(at + 300000).toISOString(), "a negative delay keeps the floor");
  for (const status of [500, 502, 503, 529]) {
    const report = await claudeWith(new Response("PRIVATE", { status }));
    assert.equal(report.status, "error"); assert.match(report.error, new RegExp(`unavailable \\(HTTP ${status}\\)`)); assert.equal(report.retryAt, undefined);
  }
  assert.match((await claudeWith(new Response("PRIVATE", { status: 404 }))).error, /refused.*HTTP 404/);
  assert.match((await claudeWith(() => { throw new TypeError("fetch failed PRIVATE"); })).error, /could not reach/);
  assert.match((await claudeWith(new Response("PRIVATE not json"))).error, /could not be read/);
  for (const report of [limited, await claudeWith(new Response("PRIVATE", { status: 503 }))]) assert.equal(JSON.stringify(report).includes("PRIVATE"), false);

  // Refresh during a 429 wait answers from the wait without calling Anthropic again.
  let clock = at, calls = 0;
  const source = createHostedClaudeUsageSource({ env: both, epoch: "fixture", now: () => clock,
    read: options => { calls++; return readClaudeUsage({ ...options, fetchApi: async () => calls === 1 ? new Response("", { status: 429 }) : Response.json({ five_hour: { utilization: 5 } }) }); } });
  assert.match((await source.fetch(ca[0].input)).error, /rate limited/);
  assert.match((await source.fetch(ca[0].input)).error, /rate limited/); assert.equal(calls, 1);
  clock = at + 300001;
  assert.equal((await source.fetch(ca[0].input)).status, "available"); assert.equal(calls, 2);
}
console.log("PASS hosted Claude 429 wait, 5xx, refused, network and unreadable responses");

// Global host discovery lists hosted work accounts even when no base profile
// token or launch is present, while session discovery stays strictly scoped.
{
  const { createHostedClaudeUsageSource } = await import("./usage/server/claude.mjs");
  const { LAUNCHER, NODE, SHARED_LAUNCHER } = await import("./usage/server/work-accounts.mjs");
  const codexId = `wa_${"e".repeat(26)}`, claudeId = `wa_${"f".repeat(26)}`;
  let workList = [
    { id: codexId, provider: "codex", alias: "Team ChatGPT", token: "at-team-codex-token" },
    { id: claudeId, provider: "claude", alias: "Team Claude", token: "sk-ant-oat01-team-claude-token" },
  ];
  const readAccounts = async () => workList;
  const sessionEnv = { HOME: env.HOME, CODEX_ACCESS_TOKEN: "", CLAUDE_CODE_OAUTH_TOKEN: "" };

  // Base providers disabled (no scope.launch) still discover work accounts globally.
  const codexOnlyWork = createHostedUsageSource({ env: { HOME: env.HOME }, epoch: "fixture", readAccounts, readSharedGrant: async () => null, read: async () => snapshot });
  const globalCodex = await codexOnlyWork.discover({ kind: "global" });
  assert.deepEqual(globalCodex, [{ key: `work-${codexId}-fixture`, label: "ChatGPT · Work · Team ChatGPT · eeeeee", harness: "Codex", provider: "codex", input: { account: `work-${codexId}-fixture` } }]);
  const claudeOnlyWork = createHostedClaudeUsageSource({ env: { HOME: env.HOME }, epoch: "fixture", readAccounts, read: async () => ({ status: "available", windows: [], balances: [] }) });
  const globalClaude = await claudeOnlyWork.discover({ kind: "global" });
  assert.deepEqual(globalClaude, [{ key: `work-${claudeId}-fixture`, label: "Claude · Work · Team Claude · ffffff", harness: "Claude Code", provider: "claude", input: { account: `work-${claudeId}-fixture` } }]);
  // Session scope without matching launcher returns nothing even when work accounts exist.
  assert.deepEqual(await codexOnlyWork.discover({ kind: "session", provider: "codex", launch: { command: "codex", args: [], env: sessionEnv } }), []);
  assert.deepEqual(await claudeOnlyWork.discover({ kind: "session", provider: "claude", launch: { command: "claude", args: [], env: sessionEnv } }), []);

  // Invalid work-accounts.json never breaks profile discovery on global scope.
  const corruptProfile = createHostedUsageSource({ env, epoch: "fixture", readAccounts: async () => { throw Error("PRIVATE_WORK_ERROR"); }, readSharedGrant: async () => null, read: async () => snapshot });
  assert.deepEqual(await corruptProfile.discover(scope), [{ key: "hosted-codex-fixture", label: "ChatGPT · Profile", harness: "Codex", provider: "codex", input: { account: "hosted-codex-fixture" } }]);
  const corruptClaude = createHostedClaudeUsageSource({ env: both, epoch: "fixture", readAccounts: async () => { throw Error("PRIVATE_WORK_ERROR"); }, read: async () => ({ status: "available", windows: [], balances: [] }) });
  assert.deepEqual(await corruptClaude.discover({ kind: "global", launch: claudeLaunch }), [{ key: "hosted-claude-fixture", label: "Claude · Profile", harness: "Claude Code", provider: "claude", input: { account: "hosted-claude-fixture" } }]);

  // Shared ChatGPT login (codex-login.json + shared-login.mjs): global & session
  // discovery, grant-fingerprint rotation, removal invalidation, and tamper rejection.
  let grantText = JSON.stringify({ url: "https://broker.invalid/oauth/token", ca_certificate: "-----BEGIN CERTIFICATE-----\nfix", refresh_token: "acc." + "a".repeat(32) + ".seed" });
  let sharedReads = 0;
  const sharedEnv = { HOME: env.HOME, CODEX_ACCESS_TOKEN: "", CLAUDE_CODE_OAUTH_TOKEN: "", OPENAI_API_KEY: "", CODEX_API_KEY: "" };
  const sharedLaunch = { command: NODE, args: [SHARED_LAUNCHER], env: sharedEnv };
  const sharedSource = createHostedUsageSource({
    env: { HOME: env.HOME },
    epoch: "fixture",
    readAccounts,
    readSharedGrant: async () => grantText,
    read: async () => snapshot,
    readShared: async () => { sharedReads++; return snapshot; },
  });
  const sharedGlobal = await sharedSource.discover({ kind: "global", launch: sharedLaunch });
  assert.equal(sharedGlobal.length, 2, "global discovery includes both shared profile and Codex work account");
  assert.match(sharedGlobal[0].key, /^shared-codex-fixture-[a-f0-9]{24}$/);
  assert.equal(sharedGlobal[1].key, `work-${codexId}-fixture`);
  assert.equal(JSON.stringify(sharedGlobal).includes("seed"), false, "no grant token in discovered account");
  assert.deepEqual(await sharedSource.discover({ kind: "session", provider: "codex", launch: sharedLaunch }), [sharedGlobal[0]], "session scope returns only shared profile");
  assert.deepEqual(await sharedSource.fetch(sharedGlobal[0].input), expected);
  assert.equal(sharedReads, 1);

  // Replacing codex-login.json invalidates the old key and emits a fresh key.
  grantText = JSON.stringify({ url: "https://broker.invalid/oauth/token", ca_certificate: "-----BEGIN CERTIFICATE-----\nfix", refresh_token: "acc." + "b".repeat(32) + ".seed" });
  assert.equal((await sharedSource.fetch(sharedGlobal[0].input)).status, "unavailable");
  assert.equal(sharedReads, 1, "replaced grant does not invoke shared reader for stale key");
  const rotated = await sharedSource.discover({ kind: "session", provider: "codex", launch: sharedLaunch });
  assert.equal(rotated.length, 1);
  assert.notEqual(rotated[0].key, sharedGlobal[0].key);
  assert.deepEqual(await sharedSource.fetch(rotated[0].input), expected);
  assert.equal(sharedReads, 2);

  // Removing codex-login.json stops shared discovery and returns unavailable on fetch.
  grantText = null;
  assert.equal((await sharedSource.fetch(rotated[0].input)).status, "unavailable");
  assert.deepEqual(await sharedSource.discover({ kind: "session", provider: "codex", launch: sharedLaunch }), []);

  // Tampered shared launches, foreign overrides, unknown scope kinds, and malformed launches are rejected.
  grantText = JSON.stringify({ url: "https://broker.invalid/oauth/token", ca_certificate: "-----BEGIN CERTIFICATE-----\nfix", refresh_token: "acc." + "c".repeat(32) + ".seed" });
  const foreignOverrides = [
    { OPENAI_API_KEY: "sk-foreign" },
    { CODEX_API_KEY: "sk-foreign" },
    { OPENAI_BASE_URL: "https://synthetic.invalid" },
    { CODEX_REFRESH_TOKEN_URL_OVERRIDE: "https://evil.invalid/oauth/token" },
    { CODEX_CA_CERTIFICATE: "/tmp/evil-ca.pem" },
    { CODEX_CONFIG: "/tmp/evil.toml" },
  ];
  const workCodexLaunch = { command: NODE, args: [LAUNCHER, codexId, "codex"], env: sessionEnv };
  for (const bad of [
    { kind: "other", provider: "codex", launch: sharedLaunch },
    { kind: "other", provider: "codex", launch: workCodexLaunch },
    { kind: "session", provider: "claude", launch: sharedLaunch },
    { kind: "session", provider: "codex", launch: { ...sharedLaunch, command: "node" } },
    { kind: "session", provider: "codex", launch: { ...sharedLaunch, args: [SHARED_LAUNCHER, "extra"] } },
    { kind: "session", provider: "codex", launch: { ...sharedLaunch, args: null } },
    { kind: "session", provider: "codex", launch: { ...sharedLaunch, env: { ...sharedEnv, CODEX_ACCESS_TOKEN: "at-leaked" } } },
    { kind: "session", provider: "codex", launch: { ...sharedLaunch, env: { ...sharedEnv, HOME: "/other" } } },
    ...foreignOverrides.map((override) => ({ kind: "session", provider: "codex", launch: { ...sharedLaunch, env: { ...sharedEnv, ...override } } })),
    ...foreignOverrides.map((override) => ({ kind: "session", provider: "codex", launch: { ...workCodexLaunch, env: { ...sessionEnv, ...override } } })),
  ]) assert.deepEqual(await sharedSource.discover(bad), []);
  for (const override of foreignOverrides) {
    const profileWithOverride = createHostedUsageSource({ env: { ...env, ...override }, epoch: "fixture", readAccounts: async () => [], readSharedGrant: async () => grantText, read: async () => snapshot, readShared: async () => snapshot });
    assert.deepEqual(await profileWithOverride.discover({ kind: "session", provider: "codex", launch: { command: "codex", args: [], env: { ...env, ...override } } }), []);
    assert.equal((await profileWithOverride.fetch({ account: "hosted-codex-fixture" })).status, "unavailable");
    assert.deepEqual(await profileWithOverride.discover({ kind: "session", provider: "codex", launch: sharedLaunch }), []);
  }
  // Malformed launch args and unknown scope kinds never throw or match on Codex or Claude.
  assert.deepEqual(await corruptProfile.discover({ kind: "session", provider: "codex", launch: { command: "codex", args: "", env } }), []);
  assert.deepEqual(await corruptProfile.discover({ kind: "other", provider: "codex", launch: { command: "codex", args: [], env } }), []);
  assert.deepEqual(await corruptClaude.discover({ kind: "session", provider: "claude", launch: { command: "claude", args: "", env: both } }), []);
  assert.deepEqual(await corruptClaude.discover({ kind: "other", provider: "claude", launch: claudeLaunch }), []);

  // Mid-fetch grant rotation invalidates the result instead of caching the replacement account under the old key.
  {
    let swapGrant = JSON.stringify({ url: "https://broker.invalid/oauth/token", ca_certificate: "-----BEGIN CERTIFICATE-----\nfix", refresh_token: "acc." + "1".repeat(32) + ".seed" });
    const swapSource = createHostedUsageSource({
      env: { HOME: env.HOME },
      epoch: "fixture",
      readAccounts: async () => [],
      readSharedGrant: async () => swapGrant,
      readShared: async () => {
        swapGrant = JSON.stringify({ url: "https://broker.invalid/oauth/token", ca_certificate: "-----BEGIN CERTIFICATE-----\nfix", refresh_token: "acc." + "2".repeat(32) + ".seed" });
        return snapshot;
      },
    });
    const beforeSwap = await swapSource.discover({ kind: "session", provider: "codex", launch: sharedLaunch });
    assert.equal(beforeSwap.length, 1);
    assert.equal((await swapSource.fetch(beforeSwap[0].input)).status, "unavailable", "mid-fetch grant swap must not cache new account under old key");
  }

  // Ensure work account session still works alongside shared launcher.
  assert.equal((await sharedSource.discover({ kind: "session", provider: "codex", launch: workCodexLaunch }))[0].key, `work-${codexId}-fixture`);

  // Graceful stop delivers SIGTERM and waits for launcher cleanup, excluding CODEX_ACCESS_TOKEN.
  const { mkdtemp, readFile, rm } = await import("node:fs/promises");
  const { tmpdir } = await import("node:os");
  const path = await import("node:path");
  const cleanDir = await mkdtemp(path.join(tmpdir(), "hosted-usage-graceful-"));
  const marker = path.join(cleanDir, "cleaned");
  try {
    const res = await readRateLimits({
      env: { ...childEnv, ...sentinels },
      command: NODE,
      args: [SHARED_LAUNCHER, "app-server"],
      gracefulStop: true,
      killGraceMs: 2000,
      includeAccessToken: false,
      timeoutMs: 3000,
      spawnProcess(command, args, options) {
        assert.equal(command, NODE);
        assert.deepEqual(args, [SHARED_LAUNCHER, "app-server"]);
        assert.equal("CODEX_ACCESS_TOKEN" in options.env, false, "shared launch omits CODEX_ACCESS_TOKEN");
        assert.equal("PASEO_PASSWORD" in options.env, false);
        return spawn(process.execPath, ["--input-type=module", "-e", `
          import fs from "node:fs";
          import readline from "node:readline";
          const keepAlive = setInterval(() => {}, 1000);
          process.on("SIGTERM", () => {
            clearInterval(keepAlive);
            fs.writeFileSync(${JSON.stringify(marker)}, "cleaned");
            process.exit(0);
          });
          readline.createInterface({ input: process.stdin }).on("line", line => {
            const m = JSON.parse(line);
            if (m.id === 1) console.log(JSON.stringify({ id: 1, result: {} }));
            if (m.id === 2) console.log(JSON.stringify({ id: 2, result: ${JSON.stringify(snapshot)} }));
          });
        `], options);
      },
    });
    assert.deepEqual(res, snapshot);
    assert.equal(await readFile(marker, "utf8"), "cleaned", "gracefulStop waits for SIGTERM cleanup");
  } finally {
    await rm(cleanDir, { recursive: true, force: true });
  }

  // Graceful stop escalates to SIGKILL after killGraceMs if the child ignores SIGTERM.
  let stubbornChild;
  const stubbornRes = await readRateLimits({
    env: childEnv,
    gracefulStop: true,
    killGraceMs: 120,
    includeAccessToken: false,
    timeoutMs: 3000,
    spawnProcess(_command, _args, options) {
      stubbornChild = spawn(process.execPath, ["--input-type=module", "-e", `
        import readline from "node:readline";
        setInterval(() => {}, 1000);
        process.on("SIGTERM", () => {});
        readline.createInterface({ input: process.stdin }).on("line", line => {
          const m = JSON.parse(line);
          if (m.id === 1) console.log(JSON.stringify({ id: 1, result: {} }));
          if (m.id === 2) console.log(JSON.stringify({ id: 2, result: ${JSON.stringify(snapshot)} }));
        });
      `], options);
      return stubbornChild;
    },
  });
  assert.deepEqual(stubbornRes, snapshot);
  await new Promise((resolve) => {
    if (stubbornChild.exitCode !== null || stubbornChild.signalCode !== null) return resolve();
    stubbornChild.once("exit", resolve);
  });
  assert.equal(stubbornChild.signalCode, "SIGKILL", "gracefulStop escalates to SIGKILL when SIGTERM is ignored");

  // Graceful stop settles immediately on spawn ENOENT without waiting for killGraceMs.
  const spawnFailStart = Date.now();
  await assert.rejects(
    readRateLimits({
      env: childEnv,
      command: "/nonexistent/codex-usage-binary",
      args: ["app-server"],
      gracefulStop: true,
      killGraceMs: 10000,
      includeAccessToken: false,
      timeoutMs: 10000,
    }),
    /could not start/,
  );
  assert.ok(Date.now() - spawnFailStart < 2000, "spawn ENOENT with gracefulStop settles without waiting killGraceMs");
}
console.log("PASS global work accounts discovery, shared ChatGPT login usage, and graceful cleanup");

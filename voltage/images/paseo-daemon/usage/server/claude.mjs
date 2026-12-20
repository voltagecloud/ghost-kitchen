// Same OAuth usage endpoint and beta as Paseo 0.19.1's native Claude collector.
// The managed token stays here; no login-store discovery or credential forwarding.
import { randomUUID, createHash } from 'node:crypto';
import { loginGroups, loginLabel, launchedAccount, readWorkAccounts, workAccountsFile } from './work-accounts.mjs';
const empty = () => ({status:'unavailable', problem:{kind:'no_quota',detail:'Claude did not report quota for this hosted account.'}});
const finite = n => typeof n === 'number' && Number.isFinite(n) && n >= 0;
// Fixed public messages: upstream bodies and network errors never reach the client.
const failed = (error, retryAt) => ({status:'error', error, ...(retryAt ? {retryAt:new Date(retryAt).toISOString()} : {})});
// Claude Code reads usage only with user:profile; `claude setup-token` grants user:inference only.
const scopeDetail = '403 · Reconnect with user:profile for quota.';
// Like Paseo's stock collector: wait at least 5 minutes after a 429, honoring longer delays.
// An upstream header is untrusted: never park a hosted account for more than a day.
const maxRateLimitWaitMs = 86400000;
const rateLimitWaitMs = (header, now) => {
  const seconds = Number(header); const at = Date.parse(header ?? '');
  const asked = header && Number.isFinite(seconds) ? seconds * 1000 : Number.isNaN(at) ? 0 : at - now;
  return Math.min(maxRateLimitWaitMs, Math.max(300000, asked));
};
// Daemon log only: the failure class and HTTP status, never a body or token.
const note = (outcome) => console.warn(`buzz-hosted-claude usage: ${outcome}`);
export async function readClaudeUsage({token, fetchApi = fetch, now = Date.now}) {
  let response;
  try {
    response = await fetchApi('https://api.anthropic.com/api/oauth/usage', {
      redirect:'error', signal:AbortSignal.timeout(15000),
      headers:{Authorization:`Bearer ${token}`,Accept:'application/json','anthropic-beta':'oauth-2025-04-20'},
    });
  } catch {
    note('request failed before a response');
    return failed('Hosted Claude could not reach the Anthropic usage service. Retry Refresh.');
  }
  try {
    if (response.status === 403) { note('HTTP 403'); return {status:'unavailable',problem:{kind:'no_quota',detail:scopeDetail}}; }
    if (response.status === 401) { note('HTTP 401'); return {status:'unavailable',problem:{kind:'rejected',status:response.status,refreshedBy:'claude'}}; }
    if (response.status === 429) {
      note('HTTP 429');
      return failed('429 · Quota rate limited. Wait for retry.', now() + rateLimitWaitMs(response.headers.get('retry-after'), now()));
    }
    if (response.status >= 500) { note(`HTTP ${response.status}`); return failed(`The Anthropic usage service is unavailable (HTTP ${response.status}). Retry Refresh later.`); }
    if (!response.ok) { note(`HTTP ${response.status}`); return failed(`Anthropic refused the hosted Claude usage request (HTTP ${response.status}).`); }
    const reader = response.body.getReader();
    const chunks = []; let size = 0;
    try {
      for (;;) {
        const {done,value} = await reader.read(); if (done) break;
        size += value.byteLength; if (size > 1024 * 1024) throw Error('Claude usage response too large.');
        chunks.push(Buffer.from(value));
      }
    } finally { reader.releaseLock(); }
    return claudeReport(JSON.parse(Buffer.concat(chunks).toString('utf8')));
  } catch {
    note('unreadable response');
    return failed('Anthropic returned a usage response that could not be read. Retry Refresh.');
  } finally { await response.body?.cancel().catch(() => {}); }
}
export function claudeReport(result) {
  const windows = [];
  for (const [key,label,duration] of [['five_hour','Session',18000],['seven_day','Weekly',604800]]) {
    const window = result?.[key]; if (!finite(window?.utilization)) continue;
    const reset = typeof window.resets_at === 'string' ? Date.parse(window.resets_at) : NaN;
    windows.push({id:key,label,summary:true,usedPct:window.utilization,remainingPct:Math.max(0,100-window.utilization),durationSeconds:duration,resetsAt:Number.isFinite(reset)?new Date(reset).toISOString():null});
  }
  return windows.length ? {status:'available',windows,balances:[]} : empty();
}
// A work account's token is read from the accounts file at each fetch (readAccounts).
export function createHostedClaudeUsageSource({env=process.env, read=readClaudeUsage, epoch=randomUUID(), now=Date.now,
  readAccounts=() => readWorkAccounts(workAccountsFile(env))}={}) {
  const token = env.CLAUDE_CODE_OAUTH_TOKEN;
  const account = `hosted-claude-${epoch}`;
  const workKey = id => `work-${id}-${epoch}`;
  const limited = new Map(); // The last 429 report per account; Refresh does not call again before its retryAt.
  const foreign = e => ['ANTHROPIC_API_KEY','ANTHROPIC_AUTH_TOKEN','ANTHROPIC_BASE_URL','CLAUDE_CODE_USE_BEDROCK','CLAUDE_CODE_USE_VERTEX','CLAUDE_CODE_USE_FOUNDRY'].some(k=>Boolean(e[k]));
  const failed = {status:'error',error:'Hosted Claude quota could not be read. Retry Refresh; check the account’s access if it persists.'};
  const safeReadAccounts = async () => {
    try { return await readAccounts(); } catch { return []; }
  };
  const matchesProfile = (scope) => {
    if (!token || foreign(env)) return false;
    if (scope.kind === 'session' && scope.provider !== 'claude') return false;
    const launch = scope.launch; const effective = launch?.env;
    return Boolean(effective) && !foreign(effective) &&
      effective.HOME === env.HOME && effective.CLAUDE_CONFIG_DIR === env.CLAUDE_CONFIG_DIR &&
      launch.command === 'claude' && Array.isArray(launch.args) && launch.args.length === 0 &&
      effective.CLAUDE_CODE_OAUTH_TOKEN === token;
  };
  const workAccount = (scope) => {
    if (scope.kind === 'session' && scope.provider !== 'claude') return null;
    const launch = scope.launch; const effective = launch?.env;
    if (!effective || foreign(effective) ||
        effective.HOME !== env.HOME || effective.CLAUDE_CONFIG_DIR !== env.CLAUDE_CONFIG_DIR) return null;
    return launchedAccount(launch, 'claude');
  };
  const workEntry = (entry) => ({
    key: workKey(entry.id),
    label: `Claude · ${loginLabel({ work: [entry] })}`,
    harness: 'Claude Code',
    provider: 'claude',
    input: { account: workKey(entry.id) },
  });
  const fetchFor = async secret => {
    // The same login may appear in both profile and work launch scopes.
    const key = createHash("sha256").update(epoch).update(secret).digest("hex");
    for (const [id, report] of limited) if (Date.parse(report.retryAt) <= now()) limited.delete(id);
    const last = limited.get(key);
    if (last && Date.parse(last.retryAt) > now()) return last;
    try { const report = await read({token:secret, now}); if (report?.retryAt) limited.set(key, report); else limited.delete(key); return report; }
    catch { return failed; }
  };
  return {
    id:'buzz-hosted-claude',label:'Hosted Claude',provider:'claude',providers:['claude'],
    async discover(scope) {
      if (scope.kind === 'global') {
        const results = [];
        if (matchesProfile(scope)) results.push({key:account,label:'Claude · Profile',harness:'Claude Code',provider:'claude',input:{account}});
        const groups = loginGroups("claude", await safeReadAccounts(), results.length > 0, token);
        return groups.map(group => ({
          ...(group.profile ? results[0] : workEntry(group.work[0])),
          label: "Claude · " + loginLabel(group),
        }));
      }
      if (scope.kind !== 'session') return [];
      if (matchesProfile(scope)) return [{key:account,label:'Claude · Profile',harness:'Claude Code',provider:'claude',input:{account}}];
      // A work account session: the account launcher, unchanged.
      const id = workAccount(scope);
      if (!id) return [];
      const found = (await safeReadAccounts()).find(entry => entry.id===id && entry.provider==='claude');
      return found ? [workEntry(found)] : [];
    },
    async fetch(input) {
      if (input?.account===account) return token && !foreign(env) ? fetchFor(token) : empty();
      let found;
      try { found = (await readAccounts()).find(entry => entry.provider==='claude' && workKey(entry.id)===input?.account); }
      catch { return failed; }
      return found ? fetchFor(found.token) : empty();
    },
  };
}

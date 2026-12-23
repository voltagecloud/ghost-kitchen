// Same rules as recorder/server/recorder.mjs: a plugin cannot import outside its
// directory. test-shared-chats.mjs fails when the two copies differ.
export const isNativeAssistant = (provider) => provider === "claude" || provider === "codex" ||
  (typeof provider === "string" && /^wa-[a-z2-7]{26}$/.test(provider));

export function utf8Prefix(value, budget) {
  const bytes = Buffer.from(value, "utf8");
  if (bytes.length <= budget) return value;
  let end = budget;
  while (end > 0 && (bytes[end] & 0xc0) === 0x80) end -= 1;
  return bytes.subarray(0, end).toString("utf8");
}

const LABEL = "[A-Za-z_]*(?:password|secret|token|api[_-]?key|private[_-]?key)";
// A run that mixes upper case, lower case and digits, like an encoded secret.
// Hex (commit SHAs, event ids, public keys) and lowercase paths do not match,
// so ordinary answers about code survive.
const opaqueSecret = (run) =>
  !/^[a-f0-9]+$/i.test(run) && /[A-Z]/.test(run) && /[a-z]/.test(run) && /[0-9]/.test(run);

// Drop entire fields containing a credential, rather than risking partial redaction.
export function scrub(value, env = process.env) {
  if (typeof value !== "string") return "";
  const secrets = Object.entries(env).filter(([key, secret]) =>
    /TOKEN|SECRET|PASSWORD|PRIVATE_KEY|API_KEY|KEYPAIR/.test(key) && secret && secret.length >= 6,
  ).map(([, secret]) => secret);
  const runs = value.match(/[A-Za-z0-9+/=_-]{40,}/g) ?? [];
  if (secrets.some((secret) => value.includes(secret)) ||
      runs.some(opaqueSecret) ||
      /-----BEGIN [^-]*PRIVATE KEY-----|\bnsec1[0-9a-z]+|\b(?:gh[pousr]_|github_pat_|xox[baprs]-|sk-[A-Za-z0-9-]|at-[A-Za-z0-9-])\S*|\bAKIA[A-Z0-9]{16}\b|\beyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+/.test(value) ||
      // Only key=value or a quoted key counts as a labeled credential, so
      // prose such as "the token = refreshed hourly" is kept.
      new RegExp(`\\b${LABEL}[=:][^\\s]|["']${LABEL}["']\\s*:\\s*\\S`, "i").test(value)) {
    return "[field omitted: possible credential]";
  }
  return value;
}

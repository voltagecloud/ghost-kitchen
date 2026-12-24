// Only a repository operation can need a GitHub credential. Partial clones
// may fetch missing blobs even for show and diff. Keep the selected grant
// bound to its owner so a different origin cannot reuse it.
export function childEnvironment(command, args, environment, raw = process.env.GITHUB_READ_TOKEN) {
  const env = { ...environment };
  for (const key of ["GITHUB_READ_TOKEN", "GITHUB_READ_TOKEN_FILE", "github_read_token", "GH_TOKEN", "GITHUB_TOKEN"]) {
    delete env[key];
  }
  if (command !== "paseo-code" && command !== "/usr/local/bin/paseo-code") return env;
  delete env.BUZZ_PRIVATE_KEY;
  if (!raw || !["clone", "fetch", "show", "diff", "view"].includes(args[0])) return env;
  const owner = /^([a-z0-9-]+)\/[a-z0-9_.-]+$/i.exec(args[1])?.[1].toLowerCase();
  if (!owner) return env;
  let tokens;
  try { tokens = raw.startsWith("{") ? JSON.parse(raw) : { "": raw }; }
  catch { throw new Error("invalid GitHub credentials"); }
  const token = Object.hasOwn(tokens, owner) ? tokens[owner] : tokens[""];
  if (token) env.GITHUB_READ_TOKEN = JSON.stringify({ [owner]: token });
  return env;
}

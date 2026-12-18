import path from "node:path";

/** Only the configured owner's CLI may supply routing directories. */
export async function discover(cli, owner, home) {
  const result = await cli(["--format", "json", "paseo", "workspace", "list", "--owner=" + owner, "--with-shared"], 30_000);
  const invalid = () => { throw new Error("Could not confirm workspaces."); };
  if (result.code !== 0 || !home) invalid();
  let list;
  try { list = JSON.parse(result.stdout); } catch { invalid(); }
  const channels = new Map();
  for (const rows of [list?.workspaces, list?.shared]) {
    if (!Array.isArray(rows) || rows.length > 32) invalid();
    for (const row of rows) {
      if (!row || typeof row.channel !== "string" || !/^[a-f0-9]{8}-(?:[a-f0-9]{4}-){3}[a-f0-9]{12}$/.test(row.channel) ||
          typeof row.directory !== "string" || !row.directory || [".", ".."].includes(row.directory) ||
          /[/\\\0]/.test(row.directory) || (rows === list.shared ? row.directory !== "@" + row.channel : row.directory.startsWith("@"))) invalid();
      if (!channels.has(row.channel)) channels.set(row.channel, {
        channel: row.channel, name: row.name || row.directory,
        directory: path.join(home, "workspaces", row.directory),
        guest: row.can_post === false,
      });
    }
  }
  return [...channels.values()];
}

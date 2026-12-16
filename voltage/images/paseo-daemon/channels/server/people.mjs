// The workspace People panel's reads and writes. Both go through the owner's
// grant with `buzz paseo channel-members`; the CLI plan refuses a change to
// yourself or to ownership, and the relay decides the rest.
import { changeResult, peopleView, readOnlyView } from "../shared/people.mjs";

const UUID = /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i;
const HEX = /^[0-9a-f]{64}$/;
const ROLES = new Set(["absent", "member", "admin", "guest"]);
const parse = (text) => { try { return JSON.parse(text); } catch { return undefined; } };

/**
 * `cli(args, timeoutMs, input?)` runs `buzz` and resolves `{ code, stdout, stderr }`;
 * `members(channel)` is the plain member read a reader falls back to.
 */
export function createPeople({ cli, owner, members }) {
  const show = () => cli(["--format", "json", "paseo", "channel-members", "show", "--owner=" + owner], 60_000);
  return {
    /** The roster, editable for an owner or admin; read-only otherwise. */
    async read({ channel }) {
      if (!UUID.test(channel)) throw new Error("people needs a channel UUID");
      const shown = await show();
      const view = shown.code === 0 ? peopleView(parse(shown.stdout), channel) : null;
      if (view) return view;
      // A guest, or a daemon without the grant, still reads the list.
      const listed = await members({ channel });
      return readOnlyView(channel, listed.members);
    },
    /** Apply `changes` (`absent`, `member`, `admin`, `guest` each) and report each one. */
    async apply({ channel, changes }) {
      if (!UUID.test(channel)) throw new Error("people needs a channel UUID");
      if (!changes.length || changes.some((change) => !HEX.test(change.pubkey) || !ROLES.has(change.role))) {
        throw new Error("people needs between one and several valid changes");
      }
      if (changes.some((change) => change.pubkey === owner)) {
        // The CLI refuses it too; this keeps the request from leaving the daemon.
        return { results: changes.map((change) => changeResult({ pubkey: change.pubkey, ok: false, reason: "own_key" })) };
      }
      const input = JSON.stringify({ changes: changes.map((change) => ({ channel_id: channel, pubkey: change.pubkey, role: change.role })) });
      const set = await cli(["--format", "json", "paseo", "channel-members", "set", "--owner=" + owner], 60_000, input);
      const results = parse(set.stdout)?.results;
      if (!Array.isArray(results)) {
        const reason = set.stderr.includes("does not include") ? "permission_missing" : "unavailable";
        return { results: changes.map((change) => changeResult({ pubkey: change.pubkey, ok: false, reason })) };
      }
      return { results: changes.map((change) => changeResult({ pubkey: change.pubkey, ...results.find((entry) => entry?.pubkey === change.pubkey) })) };
    },
  };
}

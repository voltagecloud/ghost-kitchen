import { useEffect, useRef, useState, useSyncExternalStore, type ReactNode } from "react";
import { useRpc } from "@getpaseo/plugin/client";
import {
  SettingsAction,
  SettingsCard,
  SettingsInput,
  SettingsRow,
  SettingsSection,
  SettingsSelect,
} from "@getpaseo/plugin/client/ui";
import { ChannelSettingsCard } from "./channel-settings";
import {
  candidates,
  channelMemberReasonMessage,
  gatewayNote,
  channelMembersApply,
  channelMembersRead,
  channelsWith,
  delegated,
  assignGuestsFromSetup,
  guestRolesNeedRelayUpdate,
  delegatedTransition,
  identityOf,
  isArchived,
  isPerson,
  maxChannelMemberChanges,
  memberGroups,
  npub,
  parsePublicKey,
  permits,
  personLabel,
  roleIn,
  sharedAgentsNote,
  type ChannelMemberChange,
  type ChannelMemberResult,
  type ChannelMembersSnapshot,
  type ChannelMembersUnavailable,
  type DesiredRole,
  type MemberEntry,
  type MemberRole,
} from "../shared/channel-members";
import { gatewayPermissionLabel, jobKeyOf, type SetupJob as Job } from "../shared/contracts";

type Notice = { message: string; error: boolean };

export type ChannelMembersProps = {
  targetRevision: string;
  disabled: boolean;
  job: Job | null;
  /** Your workspaces, so Channel settings can name the ones on a channel. */
  workspaces?: { channel: string; directory: string }[];
  /** On the hosted daemon: members only, acting for the owner; no Channel settings. */
  hosted?: boolean;
};

export type ChannelMembersRpc = {
  read(input: { targetRevision: string }): Promise<
    | { snapshot: ChannelMembersSnapshot; results: ChannelMemberResult[] | null }
    | { unavailable: ChannelMembersUnavailable }
  >;
  apply(input: { targetRevision: string; changes: ChannelMemberChange[] }): Promise<{ accepted: true }>;
};

export type ChannelMembersState = {
  targetRevision: string;
  /** The last confirmed read; null while unread or after a failed read. */
  data: ChannelMembersSnapshot | null;
  results: ChannelMemberResult[] | null;
  loading: boolean;
  failed: boolean;
  /** Why the roster is unavailable when the owner can fix it; null for a transient or unknown failure. */
  unavailable: ChannelMembersUnavailable | null;
  /** The selected channel's ID, or "". */
  channel: string;
  /** Owner choices not yet applied, keyed by `channel:pubkey`. Never confirmed state. */
  desired: Record<string, DesiredRole>;
  /** The pasted key text, and a counter that clears the input when bumped. */
  lookup: string;
  lookupGeneration: number;
  confirming: boolean;
  /** Secondary detail under an unavailable roster. Collapsed by default. */
  detailsOpen: boolean;
  applying: boolean;
  awaitingJob: boolean;
  blocked: boolean;
  notice: Notice | null;
};

const key = (channel: string, pubkey: string) => `${channel}:${pubkey}`;
const roleLabels: Record<MemberRole | "absent", string> = {
  owner: "Owner",
  admin: "Admin",
  member: "Member",
  guest: "Guest",
  bot: "Bot",
  absent: "Not in channel",
};
const roleLabel = (role: MemberRole | "absent" | null) => (role ? roleLabels[role] : "Unknown");
/** "an owner", "an admin", "a member" … for sentences about the user's own role. */
const asRole = (role: MemberRole | null | undefined) =>
  role ? `${role === "owner" || role === "admin" ? "an" : "a"} ${roleLabels[role].toLowerCase()}` : "of unknown role";

/** Channel names, with the ID when two channels share a name. */
export function channelLabel(snapshot: ChannelMembersSnapshot, id: string) {
  const channel = snapshot.channels.find((entry) => entry.channel_id === id);
  if (!channel) return id;
  const name = channel.name ? `#${channel.name}` : id;
  return snapshot.channels.filter((entry) => entry.name === channel.name).length > 1 ? `${name} (${id})` : name;
}

const elevated = (role: MemberRole | "absent" | null | undefined) => role === "owner" || role === "admin";

/** What adding a person to this channel gives them, from the relay's rules. */
export function addGrants(snapshot: ChannelMembersSnapshot, channel: string) {
  const view = snapshot.channels.find(({ channel_id }) => channel_id === channel);
  const name = channelLabel(snapshot, channel);
  const reading = view?.private
    ? `${name} is private: a person you add can read all of its messages, including those sent before they joined, and can post there.`
    : `${name} is open, so everyone in the community can already read it. A person you add becomes a member who can post there.`;
  return `${reading} ${sharedAgentsNote(snapshot, channel, name)} People join as members (or as read-only guests, from Ghost Kitchen Setup on your personal Paseo host); promote them to admin afterwards if needed.`;
}

/** What removing a person takes away. */
export function removeEffect(snapshot: ChannelMembersSnapshot, channel: string, person: string) {
  const view = snapshot.channels.find(({ channel_id }) => channel_id === channel);
  const name = channelLabel(snapshot, channel);
  return view?.private
    ? `${person} can no longer read or post in ${name}, or invoke the agents shared there.`
    : `${person} is no longer a member of ${name} and can no longer invoke the agents shared there. ${name} is open, so they can still read it.`;
}

export type PendingChange = ChannelMemberChange & { from: MemberRole | "absent" };

/** Choices that still change something against the last confirmed read. */
export function pendingChanges(state: ChannelMembersState): PendingChange[] {
  const { data } = state;
  if (!data) return [];
  const changes: PendingChange[] = [];
  for (const [pair, role] of Object.entries(state.desired)) {
    const [channel, pubkey] = pair.split(":");
    const from = roleIn(data, channel, pubkey);
    if (from === null || from === role) continue;
    changes.push({ channel_id: channel, pubkey, role, from });
  }
  return changes.sort((a, b) => a.channel_id.localeCompare(b.channel_id) || a.pubkey.localeCompare(b.pubkey));
}

/** The review line for one change, naming the person by name and key. */
export function describeChange(data: ChannelMembersSnapshot, change: PendingChange) {
  const person = personLabel(data, change.pubkey);
  const channel = channelLabel(data, change.channel_id);
  if (change.role === "absent") return `Remove ${person} from ${channel}`;
  if (change.from === "absent") return `Add ${person} to ${channel} as ${change.role === "guest" ? "a read-only guest" : "a member"}`;
  if (change.role === "guest") return `Make ${person} a read-only guest of ${channel}, no longer ${roleLabel(change.from).toLowerCase()}`;
  if (change.role === "admin") return `Make ${person} an admin of ${channel}`;
  return `Make ${person} a member of ${channel}, no longer ${roleLabel(change.from).toLowerCase()}`;
}

/** Whether `role` for `pubkey` in `channel` is a choice this section offers. */
function allowed(data: ChannelMembersSnapshot, channel: string, pubkey: string, role: DesiredRole) {
  if (isArchived(data, channel) || !isPerson(data, channel, pubkey)) return false;
  const from = roleIn(data, channel, pubkey);
  if (from === null || from === role) return true;
  if (role === "guest" && !data.guest_assignment) return false;
  if (from === "absent") return (role === "member" || (role === "guest" && !delegated(data))) && data.community_known && !!identityOf(data, pubkey)?.community && permits(data, "channel-members");
  if (delegated(data)) return delegatedTransition(data, channel, from, role);
  if (from === "owner") return role === "absent" && !soleOwner(data, channel, pubkey);
  return true;
}

function soleOwner(data: ChannelMembersSnapshot, channel: string, pubkey: string) {
  const owners = data.channels.find(({ channel_id }) => channel_id === channel)?.members?.filter(({ role }) => role === "owner") ?? [];
  return owners.length === 1 && owners[0].pubkey === pubkey;
}

export function createChannelMembersController(rpc: ChannelMembersRpc) {
  let state: ChannelMembersState = {
    targetRevision: "",
    data: null,
    results: null,
    loading: false,
    failed: false,
    unavailable: null,
    channel: "",
    desired: {},
    lookup: "",
    lookupGeneration: 0,
    confirming: false,
    detailsOpen: false,
    applying: false,
    awaitingJob: false,
    blocked: false,
    notice: null,
  };
  let generation = 0;
  let readQueued = false;
  let jobKey: string | null | undefined;
  // The job key when the apply was sent (a status reply that shows its job's
  // end can arrive before the reply that accepts it), and whether it was seen
  // running since.
  let applyJob: { key: string | null | undefined; sawRunning: boolean } | null = null;
  let active = true;
  const listeners = new Set<() => void>();
  const set = (patch: Partial<ChannelMembersState>) => {
    state = { ...state, ...patch };
    listeners.forEach((listener) => listener());
  };
  const editable = () => active && !!state.data && !state.blocked && !state.loading && !state.applying && !state.awaitingJob;

  const read = async () => {
    if (!active || state.blocked || state.loading || state.applying || !state.targetRevision) {
      readQueued = true;
      return;
    }
    readQueued = false;
    const mine = ++generation;
    const { targetRevision } = state;
    set({ loading: true });
    try {
      const reply = await rpc.read({ targetRevision });
      if (mine !== generation) return;
      if ("unavailable" in reply) {
        // The roster stays unknown until a read succeeds; Refresh stays available.
        set({ data: null, results: null, loading: false, failed: true, unavailable: reply.unavailable, confirming: false, notice: null });
        return;
      }
      const { snapshot, results } = reply;
      // Keep only choices that are still offered and still change something.
      const desired: Record<string, DesiredRole> = {};
      for (const [pair, role] of Object.entries(state.desired)) {
        const [channel, pubkey] = pair.split(":");
        const from = roleIn(snapshot, channel, pubkey);
        if (from !== null && from !== role && allowed(snapshot, channel, pubkey, role)) desired[pair] = role;
      }
      const channel = snapshot.channels.some(({ channel_id }) => channel_id === state.channel)
        ? state.channel
        : (snapshot.channels[0]?.channel_id ?? "");
      set({ data: snapshot, results, loading: false, failed: false, unavailable: null, desired, channel, confirming: false });
    } catch {
      if (mine !== generation) return;
      // Unknown, never empty: drop the stale view and keep the choices.
      set({
        data: null,
        loading: false,
        failed: true,
        unavailable: null,
        confirming: false,
        notice: { message: "Could not read your channels and their members. Who is in them is unknown; nobody is shown as in or out of any channel. Refresh to retry.", error: true },
      });
    }
  };

  const drain = () => {
    if (readQueued && active && !state.blocked && !state.loading && !state.applying) void read();
  };

  const choose = (channel: string, pubkey: string, role: DesiredRole) => {
    if (!editable()) return;
    const data = state.data!;
    if (!allowed(data, channel, pubkey, role)) return;
    const from = roleIn(data, channel, pubkey);
    if (from === null) return;
    const desired = { ...state.desired };
    if (from === role) delete desired[key(channel, pubkey)];
    else desired[key(channel, pubkey)] = role;
    if (Object.keys(desired).length > maxChannelMemberChanges) {
      set({ notice: { message: `Apply at most ${maxChannelMemberChanges} changes at once.`, error: true } });
      return;
    }
    set({ desired, confirming: false, notice: null });
  };

  const submit = async () => {
    const changes = pendingChanges(state);
    if (!editable() || !changes.length) return;
    set({ applying: true, confirming: false, notice: null });
    const mine = generation, key = jobKey;
    try {
      await rpc.apply({
        targetRevision: state.targetRevision,
        changes: changes.map(({ channel_id, pubkey, role }) => ({ channel_id, pubkey, role })),
      });
      if (mine !== generation) return;
      applyJob = { key, sawRunning: false };
      set({ applying: false, awaitingJob: true, desired: {}, results: null });
    } catch {
      if (mine !== generation) return;
      set({
        applying: false,
        notice: { message: "The apply was not acknowledged. Refresh to see the current members before retrying.", error: true },
      });
      readQueued = true;
      drain();
    }
  };

  return {
    getSnapshot: () => state,
    subscribe(listener: () => void) {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
    /** Mirror the parent's props. Safe to call on every render. */
    configure(props: { targetRevision: string; blocked: boolean; job: Job | null }) {
      const jobState = jobKeyOf(props.job);
      const finished = jobKey !== undefined && jobState !== jobKey && jobState !== "running";
      jobKey = jobState;
      active = true;
      if (props.blocked !== state.blocked) set({ blocked: props.blocked });
      if (props.targetRevision !== state.targetRevision) {
        generation += 1;
        applyJob = null;
        set({
          targetRevision: props.targetRevision,
          data: null,
          results: null,
          loading: false,
          failed: false,
          unavailable: null,
          channel: "",
          desired: {},
          lookup: "",
          lookupGeneration: state.lookupGeneration + 1,
          confirming: false,
          applying: false,
          awaitingJob: false,
          notice: null,
        });
        readQueued = true;
      }
      if (state.awaitingJob && applyJob) {
        if (jobState === "running") applyJob.sawRunning = true;
        else if (finished || applyJob.sawRunning || jobState !== applyJob.key) {
          applyJob = null;
          set({ awaitingJob: false });
          readQueued = true;
        }
      }
      // Other setup jobs (Prepare workspace, Agents in channels) change rosters too.
      if (finished && !state.awaitingJob) readQueued = true;
      if (!state.data && !state.failed && !state.loading) readQueued = true;
      drain();
    },
    /** Also the explicit way out of an apply whose job end was not seen. */
    refresh() {
      if (!active || state.blocked || state.loading || state.applying) return;
      applyJob = null;
      set({ notice: null, confirming: false, awaitingJob: false });
      void read();
    },
    toggleDetails() {
      if (active) set({ detailsOpen: !state.detailsOpen });
    },
    selectChannel(channel: string) {
      if (!active || !state.data?.channels.some(({ channel_id }) => channel_id === channel)) return;
      set({ channel, confirming: false, lookup: "", lookupGeneration: state.lookupGeneration + 1 });
    },
    /** Record a choice. Only people, only offered roles, and never unknown rosters. */
    choose,
    /** Drop the pending choice for one person. */
    clear(channel: string, pubkey: string) {
      if (!editable() || !state.desired[key(channel, pubkey)]) return;
      const desired = { ...state.desired };
      delete desired[key(channel, pubkey)];
      set({ desired, confirming: false, notice: null });
    },
    setLookup(text: string) {
      if (active) set({ lookup: text });
    },
    /** Add the person a pasted key named, then clear the input. */
    addLookup() {
      const pubkey = parsePublicKey(state.lookup);
      if (!state.data || !pubkey || !state.channel) return;
      choose(state.channel, pubkey, "member");
      if (state.desired[key(state.channel, pubkey)] === "member")
        set({ lookup: "", lookupGeneration: state.lookupGeneration + 1 });
    },
    discard() {
      if (!editable()) return;
      set({ desired: {}, confirming: false, notice: null });
    },
    /** Removals need an explicit confirmation naming each person and channel. */
    apply() {
      if (!editable() || !pendingChanges(state).length) return;
      if (pendingChanges(state).some(({ role }) => role === "absent")) set({ confirming: true });
      else void submit();
    },
    confirm() {
      if (state.confirming) void submit();
    },
    cancel() {
      if (state.confirming) set({ confirming: false });
    },
    /** Fence in-flight results after unmount; a later configure() resumes. */
    dispose() {
      active = false;
      generation += 1;
      if (state.loading) {
        state = { ...state, loading: false };
        readQueued = true;
      }
      if (state.applying) state = { ...state, applying: false, awaitingJob: true };
    },
  };
}

export type ChannelMembersController = ReturnType<typeof createChannelMembersController>;

export type LookupResult = { label: string; hint?: string; addable: boolean; error: boolean };

/** What a pasted key names, shown back before it can be added. */
export function lookupResult(data: ChannelMembersSnapshot, channel: string, text: string): LookupResult | null {
  if (!text.trim()) return null;
  const pubkey = parsePublicKey(text);
  if (!pubkey) return { label: "Not an npub or a 64-character hex public key.", addable: false, error: true };
  if (pubkey === data.owner) return { label: "That is your own key.", addable: false, error: true };
  const identity = identityOf(data, pubkey);
  const person = personLabel(data, pubkey);
  const name = channelLabel(data, channel);
  const role = roleIn(data, channel, pubkey);
  if (identity && identity.class !== "person")
    return {
      label: `${person} is ${identity.class === "own_agent" ? "one of your agents" : identity.class === "own_gateway" ? "your hosted daemon's gateway" : identity.class === "agent" ? `an agent of ${identity.owner ? personLabel(data, identity.owner) : "an unverified owner"}` : `a gateway of ${identity.owner ? personLabel(data, identity.owner) : "another owner"}`}.`,
      hint: `Agents and gateways are never added here. ${delegated(data) ? hostedAgentSharing : "Manage your own agents in Agents in channels."}`,
      addable: false,
      error: true,
    };
  if (role !== "absent" && role !== null)
    return { label: `${person} is already in ${name} as ${roleLabel(role).toLowerCase()}.`, addable: false, error: false };
  if (!data.community_known)
    return { label: "The relay's community member list could not be read, so nobody can be added. Refresh to retry.", addable: false, error: true };
  if (!identity?.community)
    return {
      label: `No member of this Ghost Kitchen community has the key ${npub(pubkey)}.`,
      hint: "Only community members can be added. Ask the relay operator to admit them first.",
      addable: false,
      error: true,
    };
  const elsewhere = channelsWith(data, pubkey).map(({ channel_id }) => channelLabel(data, channel_id));
  return {
    label: `${person}${identity.name ? "" : ", no profile name"}`,
    hint: `${npub(pubkey)}. ${elsewhere.length ? `Already in ${elsewhere.join(", ")}.` : "In none of your channels."}`,
    addable: true,
    error: false,
  };
}

function resultMessage(data: ChannelMembersSnapshot | null, result: ChannelMemberResult) {
  const person = data ? personLabel(data, result.pubkey) : `Person ${result.pubkey.slice(0, 8)}`;
  const channel = data ? channelLabel(data, result.channel_id) : result.channel_id;
  const note = gatewayNote(result.gateways, person);
  return `${channelMemberReasonMessage(result.reason ?? "unconfirmed", person, channel)}${note ? ` ${note}` : ""}`;
}

function readOnlyHint(data: ChannelMembersSnapshot, entry: MemberEntry) {
  const kind = entry.identity?.class;
  const owner = entry.identity?.owner ? personLabel(data, entry.identity.owner) : null;
  const what =
    kind === "own_agent" ? "Your agent"
    : kind === "own_gateway" ? "Your hosted daemon's gateway"
    : kind === "agent" ? `Agent of ${owner ?? "an unverified owner"}`
    : kind === "gateway" ? `Gateway of ${owner ?? "another owner"}`
    : entry.role === "bot" ? "Bot"
    : "Not shown as a person";
  return `${what} · ${roleLabel(entry.role)}.`;
}

/** Where agent sharing lives. The hosted host has no such control, and Manage channel members does not grant it. */
export const hostedAgentSharing =
  "Agent sharing is managed on your enrolled personal host under Manage channels and agents → Agents in channels. Manage channel members does not enable it.";

/** The grant is inactive: a pending personal enrollment shows Hosted daemon, not Credentials & API keys. */
export const renewGrantPath = "On your enrolled personal host, open Ghost Kitchen Setup → Hosted daemon → Edit enrollment and credentials → Run setup";

/** Channel management on the personal host opens the same guarded permissions form as the credentials section. */
export const reviewPermissionsPath = "Ghost Kitchen Setup → Channels and agents → Review permissions";
const reviewPermissionsAdvanced = "Credentials & API keys → Edit enrollment and credentials → Hosted channel permissions → Review permissions";

/** Four separate ideas people mix up; kept to one short sentence each. */
export const accessModel =
  "Channel membership puts someone in a channel; what they can read depends on the channel. Admin rights let a member change people and settings. Who may invoke an agent is set separately, in Agents in channels.";

/** Safe, fixed text for a roster the owner can restore. Never a raw error. */
export function unavailableRows(reason: ChannelMembersUnavailable) {
  return reason === "permission_missing"
    ? {
        label: "Channel members: unknown.",
        error: "Missing permission: your owner's grant to this hosted daemon does not include Manage channel members.",
        hints: [
          `To allow it, on your personal host open ${reviewPermissionsPath}. Turn on Manage channel members, save only if you want the daemon to have it, then press Refresh here.`,
        ],
        details: [
          "Manage channel members lets this hosted daemon read who is in your channels, add community members as regular members, and remove regular members, within your owner's role. Nobody is shown as in or out until a read succeeds.",
          `Advanced: the same form is under ${reviewPermissionsAdvanced}.`,
          accessModel,
        ],
      }
    : {
        label: "Channel members: unknown.",
        error: "Inactive delegation: your owner's grant to this hosted daemon is not active. This is not a missing permission.",
        hints: [`${renewGrantPath}. Then come back here and press Refresh.`],
        details: [accessModel],
      };
}

function UnavailableDetails({ details, open, onToggle }: { details: string[]; open: boolean; onToggle: () => void }) {
  return (
    <>
      <SettingsAction label="Why this happens and how access works" actionLabel={open ? "Hide details" : "Show details"} onPress={onToggle} />
      {open && details.map((hint) => <SettingsRow key={hint} label={hint} />)}
    </>
  );
}

/** Pure view of a snapshot. Uses no hooks. */
/** What the hosted daemon can do in a channel, from the grant and the owner's role. */
export function delegatedHint(data: ChannelMembersSnapshot, elevatedRole: boolean) {
  const actions = [
    permits(data, "channel-members") && "add people as members",
    elevatedRole && permits(data, "channel-members") && "remove members",
    elevatedRole && permits(data, "channel-admins") && "promote members to admin and demote admins",
  ].filter(Boolean);
  const can = actions.length ? `This hosted daemon can ${actions.join(", ")} here.` : "This hosted daemon cannot change anyone here.";
  const role = elevatedRole ? " An admin is made a member before removal." : " Only owners and admins remove people or change roles, so your owner's role limits this.";
  return `${can}${role} ${assignGuestsFromSetup}.`;
}

export function ChannelMembersView({
  snapshot,
  controller,
  settings,
  hosted = false,
}: {
  snapshot: ChannelMembersState;
  controller: ChannelMembersController;
  /** The hosted daemon's view: agent sharing is not managed from it. */
  hosted?: boolean;
  /** Renders Channel settings for the selected channel. */
  settings?: (channel: string, name: string) => ReactNode;
}) {
  const { data, channel, loading, failed, unavailable, blocked, applying, awaitingJob, confirming, notice } = snapshot;
  const locked = blocked || loading || applying || awaitingJob;
  const pending = pendingChanges(snapshot);
  const removals = pending.filter(({ role }) => role === "absent");
  const failures = (snapshot.results ?? []).filter(({ ok }) => !ok);
  const view = data?.channels.find(({ channel_id }) => channel_id === channel);
  const groups = data && channel ? memberGroups(data, channel) : null;
  const mine = view?.role;
  const archived = !!view?.archived;
  const canManage = elevated(mine) && !archived;
  const acting = !!data && delegated(data);
  const addable = data && channel && view?.members ? candidates(data, channel) : [];
  const name = data && channel ? channelLabel(data, channel) : "";
  const lookup = data && channel && view?.members ? lookupResult(data, channel, snapshot.lookup) : null;
  return (
    <SettingsSection title="People in channels">
      <SettingsCard>
        {hosted && !(data && delegated(data)) && (
          <SettingsRow
            label="Acting for your owner key as this hosted daemon. Nothing changes until you review and apply."
            hint={hostedAgentSharing}
          />
        )}
        {data && delegated(data) ? (
          <SettingsRow
            label="Acting for your owner key as this hosted daemon. Nothing changes until you review and apply."
            hint={`Your owner's grant allows: ${data.permissions.filter((p) => p !== "channel-create").map(gatewayPermissionLabel).join(", ") || "nothing here"}. The relay checks every change against that grant and your owner's current role in the channel. Ownership, agent sharing and gateways never change here. ${hostedAgentSharing}`}
          />
        ) : hosted ? null : (
          <SettingsRow
            label="See who is in each of your channels, and add or remove teammates. Nothing changes until you review and apply."
            hint="Your own agents are managed in Agents in channels. Agents and gateways are listed here but never changed here."
          />
        )}
        <SettingsAction
          label={loading ? "Reading members from the relay…" : failed && !data && unavailable ? "After fixing this on your personal host, re-read channel members" : "Re-read channel members from the relay"}
          actionLabel="Refresh"
          disabled={blocked || loading || applying}
          onPress={() => controller.refresh()}
        />
        {failed && !data && unavailable && (() => {
          const { label, error, hints, details } = unavailableRows(unavailable);
          return (
            <>
              <SettingsRow label={label} error={error} />
              {hints.map((hint) => <SettingsRow key={hint} label={hint} />)}
              <UnavailableDetails details={details} open={snapshot.detailsOpen} onToggle={() => controller.toggleDetails()} />
            </>
          );
        })()}
        {failed && !data && !unavailable && (
          <SettingsRow label="Channel members: unknown." error="The last read failed, so nobody is shown as in or out of any channel. Press Refresh to retry." />
        )}
        {awaitingJob && <SettingsRow label="Applying your changes. Wait for the setup job to finish; the view then re-reads the relay." />}
        {data && data.channels.length === 0 && (
          <SettingsRow label={acting ? "This hosted daemon is not in any stream or forum channel where your owner posts. It is added to the channels it creates; your owner can add it to others." : "You are not a posting member of any stream or forum channel."} />
        )}
        {data && data.channels.length > 0 && (
          <SettingsSelect
            label="Channel"
            value={channel}
            disabled={locked || confirming}
            onValueChange={(value) => controller.selectChannel(value)}
            options={data.channels.map(({ channel_id, role, archived }) => ({
              label: `${channelLabel(data, channel_id)}${archived ? " · archived" : ""} · ${acting ? "your owner is" : "you are"} ${asRole(role)}`,
              value: channel_id,
            }))}
          />
        )}
        {data?.warnings.map((warning) => <SettingsRow key={warning} label={warning} />)}
      </SettingsCard>
      {data && view && settings?.(channel, name)}
      {data && view && groups && (
        <SettingsCard>
          {!view.members ? (
            <SettingsRow label={`Members of ${name}: unknown.`} error="Its roster could not be read; refresh to read it again." />
          ) : (
            <>
              <SettingsRow
                label={`${acting ? "Your owner is" : "You are"} ${asRole(mine)} of ${name}.`}
                hint={
                  archived
                    ? `${name} is archived, so its members are shown but cannot change. Unarchive it in Channel settings to manage them.`
                    : acting
                    ? delegatedHint(data, canManage)
                    : canManage
                    ? "Owners and admins can add people, promote them to admin, demote them, and remove them. You cannot remove or demote yourself here."
                    : "You can add people as members. Only owners and admins can remove people or change roles."
                }
              />
              {groups.people.length === 0 && <SettingsRow label={`No other people are in ${name}.`} />}
              {groups.people.map(({ pubkey, role }) => {
                const person = personLabel(data, pubkey);
                const choice = snapshot.desired[key(channel, pubkey)];
                const now = `Now: ${roleLabel(role)}.`;
                const hint = choice ? `${now} Pending: ${roleLabel(choice)}.` : now;
                const sole = role === "owner" && soleOwner(data, channel, pubkey);
                if (!canManage || sole)
                  return (
                    <SettingsRow
                      key={pubkey}
                      label={person}
                      hint={sole ? `${now} The only owner of ${name}; they cannot be removed.` : now}
                    />
                  );
                const options: { label: string; value: string }[] = (
                  role === "owner"
                    ? [{ label: "Owner", value: "owner" }, { label: "Remove from channel", value: "absent" }]
                    : [
                        { label: "Guest (read-only)", value: "guest" },
                        { label: "Member", value: "member" },
                        { label: "Admin", value: "admin" },
                        { label: "Remove from channel", value: "absent" },
                      ]
                ).filter(({ value }) => (value !== "guest" || role === "guest" || data.guest_assignment) && (value === role || !acting || delegatedTransition(data, channel, role, value as DesiredRole)));
                if (options.length < 2)
                  return (
                    <SettingsRow
                      key={pubkey}
                      label={person}
                      hint={`${now} ${role === "admin" && permits(data, "channel-members") && !permits(data, "channel-admins") ? "An admin is made a member before removal, which needs Manage channel admins." : "This hosted daemon cannot change this person here."}`}
                    />
                  );
                return (
                  <SettingsSelect
                    key={pubkey}
                    label={person}
                    value={choice ?? role}
                    hint={hint}
                    disabled={locked || confirming}
                    onValueChange={(value) => {
                      if (value === "absent" || value === "member" || value === "admin" || value === "guest") controller.choose(channel, pubkey, value);
                      else controller.clear(channel, pubkey);
                    }}
                    options={options}
                  />
                );
              })}
              {groups.self && (
                <SettingsRow
                  label={`${acting ? "Your owner" : "You"}, ${personLabel(data, groups.self.pubkey)}`}
                  hint={`${roleLabel(groups.self.role)}. ${acting ? "Your owner's membership never changes here." : "You cannot remove or demote yourself here."}`}
                />
              )}
            </>
          )}
        </SettingsCard>
      )}
      {data && view?.members && groups && groups.yours.length + groups.others.length > 0 && (
        <SettingsCard>
          <SettingsRow
            label={`Agents and gateways in ${name}`}
            hint={delegated(data) ? `Read-only here. ${hostedAgentSharing} Other owners manage theirs.` : "Read-only here. Add, remove or share your own agents in Agents in channels; other owners manage theirs."}
          />
          {[...groups.yours, ...groups.others].map((entry) => (
            <SettingsRow key={entry.pubkey} label={personLabel(data, entry.pubkey)} hint={readOnlyHint(data, entry)} />
          ))}
        </SettingsCard>
      )}
      {data && view?.members && !archived && permits(data, "channel-members") && (
        <SettingsCard>
          <SettingsRow label={`Add a person to ${name}`} hint={addGrants(data, channel)} />
          {!data.community_known ? (
            <SettingsRow label="Nobody can be added." error="The relay's community member list could not be read. Refresh to retry." />
          ) : (
            <>
              {addable.length > 0 ? (
                <SettingsSelect
                  label="Community members not in this channel"
                  hint="Names are not unique: check the short key and the channels each person is already in."
                  value=""
                  disabled={locked || confirming}
                  onValueChange={(pubkey) => pubkey && controller.choose(channel, pubkey, "member")}
                  options={[
                    { label: "Choose a person", value: "" },
                    ...addable
                      .filter(({ pubkey }) => !snapshot.desired[key(channel, pubkey)])
                      .map(({ pubkey }) => {
                        const elsewhere = channelsWith(data, pubkey).map(({ channel_id }) => channelLabel(data, channel_id));
                        return {
                          label: `${personLabel(data, pubkey)} · ${elsewhere.length ? `in ${elsewhere.join(", ")}` : "in none of your channels"}`,
                          value: pubkey,
                        };
                      }),
                  ]}
                />
              ) : (
                <SettingsRow label={`Every community member who is a person is already in ${name}.`} />
              )}
              {addable.length > 0 &&
                (acting ? (
                  <SettingsRow label="Add as a read-only guest" hint={`${assignGuestsFromSetup}: this hosted daemon can only add members.`} />
                ) : !data.guest_assignment ? (
                  <SettingsRow label="Add as a read-only guest" hint={`${guestRolesNeedRelayUpdate}.`} />
                ) : (
                  <SettingsSelect
                    label="Add a community member as a read-only guest"
                    hint="A guest can read this channel but cannot post, react or invoke agents. They are added directly as a guest, never as a member first."
                    value=""
                    disabled={locked || confirming}
                    onValueChange={(pubkey) => pubkey && controller.choose(channel, pubkey, "guest")}
                    options={[
                      { label: "Choose a person", value: "" },
                      ...addable
                        .filter(({ pubkey }) => !snapshot.desired[key(channel, pubkey)])
                        .map(({ pubkey }) => ({ label: personLabel(data, pubkey), value: pubkey })),
                    ]}
                  />
                ))}
              <SettingsInput
                key={`lookup-${snapshot.lookupGeneration}`}
                label="Or paste a public key"
                hint="An npub or a 64-character hex key. It is shown with its profile before you can add it."
                placeholder="npub1…"
                disabled={locked || confirming}
                onChangeText={(text) => controller.setLookup(text)}
              />
              {lookup && !lookup.addable && (
                <SettingsRow label={lookup.label} hint={lookup.hint} error={lookup.error ? "This key cannot be added." : undefined} />
              )}
              {lookup?.addable && (
                <SettingsAction
                  label={`${lookup.label}. ${lookup.hint}`}
                  actionLabel="Add as member"
                  disabled={locked || confirming}
                  onPress={() => controller.addLookup()}
                />
              )}
            </>
          )}
        </SettingsCard>
      )}
      {data && pending.length > 0 && (
        <SettingsCard>
          <SettingsRow
            label={`Review ${pending.length === 1 ? "1 pending change" : `${pending.length} pending changes`}. These are your choices, not the relay's state, until you apply them.`}
          />
          {pending.map((change) => (
            <SettingsRow
              key={key(change.channel_id, change.pubkey)}
              label={describeChange(data, change)}
              hint={`Key: ${npub(change.pubkey)}. ${roleLabel(change.from)} → ${roleLabel(change.role)}.${change.from === "absent" ? ` ${sharedAgentsNote(data, change.channel_id, channelLabel(data, change.channel_id))}` : ""}`}
            />
          ))}
          {confirming ? (
            <>
              {removals.map((change) => {
                const person = personLabel(data, change.pubkey);
                return (
                  <SettingsRow
                    key={`remove-${key(change.channel_id, change.pubkey)}`}
                    label={`Remove ${person} from ${channelLabel(data, change.channel_id)}?`}
                    hint={`Key: ${npub(change.pubkey)}. ${removeEffect(data, change.channel_id, person)}`}
                  />
                );
              })}
              <SettingsAction
                label={removals.length === 1 ? "Confirm this removal and apply every pending change" : `Confirm these ${removals.length} removals and apply every pending change`}
                actionLabel="Remove and apply"
                disabled={locked}
                onPress={() => controller.confirm()}
              />
              <SettingsAction label="Go back to the pending changes without applying" actionLabel="Keep editing" disabled={locked} onPress={() => controller.cancel()} />
            </>
          ) : (
            <>
              <SettingsAction
                label={acting ? "Apply with this hosted daemon's grant, then re-read the relay" : "Apply with your owner key, then re-read the relay"}
                actionLabel="Apply changes"
                disabled={locked}
                onPress={() => controller.apply()}
              />
              <SettingsAction label="Drop every pending change" actionLabel="Discard" disabled={locked} onPress={() => controller.discard()} />
            </>
          )}
        </SettingsCard>
      )}
      {failures.length > 0 && (
        <SettingsCard>
          <SettingsRow label="Some changes from the last apply did not complete." />
          {failures.map((result) => (
            <SettingsRow
              key={`failed-${key(result.channel_id, result.pubkey)}`}
              label={data ? `${personLabel(data, result.pubkey)} in ${channelLabel(data, result.channel_id)}` : "A requested change"}
              hint={`Requested: ${roleLabel(result.requested)}. Confirmed after the apply: ${roleLabel(result.confirmed)}.`}
              error={resultMessage(data, result)}
            />
          ))}
        </SettingsCard>
      )}
      {notice && <SettingsRow label={notice.error ? "People in channels needs attention." : notice.message} error={notice.error ? notice.message : undefined} />}
    </SettingsSection>
  );
}

/** A controller configured with the first props, so the first render is correct. */
export function startChannelMembers(
  rpc: ChannelMembersRpc,
  props: Parameters<ChannelMembersController["configure"]>[0],
) {
  const controller = createChannelMembersController(rpc);
  controller.configure(props);
  return controller;
}

/**
 * "People in channels" for an admitted, configured owner host. Each target
 * gets its own controller, so a previous target's choices never render.
 */
export function ChannelMembers(props: ChannelMembersProps) {
  return <TargetChannelMembers key={props.targetRevision} {...props} />;
}

function TargetChannelMembers({ targetRevision, disabled, job, workspaces = [], hosted = false }: ChannelMembersProps) {
  const read = useRpc(channelMembersRead);
  const apply = useRpc(channelMembersApply);
  const calls = useRef({ read, apply });
  calls.current = { read, apply };
  const blocked = disabled || job?.phase === "running";
  const [controller] = useState(() =>
    startChannelMembers(
      { read: (input) => calls.current.read(input), apply: (input) => calls.current.apply(input) },
      { targetRevision, blocked, job },
    ),
  );
  useEffect(() => controller.configure({ targetRevision, blocked, job }));
  useEffect(() => () => controller.dispose(), [controller]);
  const snapshot = useSyncExternalStore(controller.subscribe, controller.getSnapshot, controller.getSnapshot);
  return (
    <ChannelMembersView
      snapshot={snapshot}
      controller={controller}
      hosted={hosted}
      settings={hosted ? undefined : (channel, name) => (
        <ChannelSettingsCard
          targetRevision={targetRevision}
          channel={channel}
          fallbackName={name}
          workspaces={workspaces.filter((workspace) => workspace.channel === channel).map(({ directory }) => directory)}
          disabled={disabled}
          job={job}
          onApplied={() => controller.refresh()}
        />
      )}
    />
  );
}

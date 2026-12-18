// The workspace People panel: the workspace channel's roster with each
// person's gateways under them. An owner or admin adds people, removes them
// and changes roles; everyone else reads. The CLI refuses a change to
// yourself or to ownership, and the panel shows each reason it reports.
import type { PluginClientContext, PluginWorkspacePanelProps } from "@getpaseo/plugin/client";
import { useRpc } from "@getpaseo/plugin/client";
import { ScrollView, SettingsAction, SettingsCard, SettingsRow, SettingsSelect } from "@getpaseo/plugin/client/ui";
import { useCallback, useEffect, useRef, useState } from "react";
import { View } from "react-native";
import type { z } from "zod";
import { workspacePeople, workspacePeopleSet, type ActivitySnapshot, type InboxSnapshot } from "../shared/contracts";
import { GUEST_FROM_SETUP, ROLES, reasonText } from "../shared/people.mjs";
import { useWorkspaceBoard } from "./workspace-row";

type View_ = z.infer<typeof workspacePeople.output>;
type Result = z.infer<typeof workspacePeopleSet.output>["results"][number];
type Gateway = View_["people"][number]["gateways"][number];

const short = (pubkey: string) => `${pubkey.slice(0, 8)}…`;
const flagText = (flag: Gateway["flag"]) =>
  flag === "person_gone" ? "Its person is no longer in this channel." : flag === "person_restricted" ? "Its person is a guest, but this gateway can still post." : "";

/** The panel for the channel of the workspace it is open in. */
export function peoplePanel(useActivity: () => ActivitySnapshot | null, useInbox: () => InboxSnapshot | null) {
  return function PeoplePanel({ workspaceId, host }: PluginWorkspacePanelProps) {
    // Held in refs: a host may hand back a new function each render, and a
    // changing one must not restart the read.
    const read = useRpc(workspacePeople);
    const write = useRpc(workspacePeopleSet);
    const readRpc = useRef(read);
    const writeRpc = useRef(write);
    readRpc.current = read;
    writeRpc.current = write;
    const board = useWorkspaceBoard(workspaceId, host.id, useActivity(), useInbox());
    const channel = board?.channel.channel ?? null;
    const [view, setView] = useState<View_ | null>(null);
    const [error, setError] = useState("");
    const [notes, setNotes] = useState<Record<string, Result>>({});
    const [busy, setBusy] = useState(false);
    // Only the newest read or write may set the view.
    const generation = useRef(0);

    const load = useCallback(async () => {
      if (!channel) return;
      const mine = ++generation.current;
      try {
        const next = await readRpc.current({ channel });
        if (mine === generation.current) { setView(next); setError(""); }
      } catch {
        if (mine === generation.current) setError("The people in this channel could not be loaded. Retry.");
      }
    }, [channel]);
    useEffect(() => { setView(null); setNotes({}); void load(); }, [load]);

    const change = async (pubkey: string, role: "absent" | "member" | "admin" | "guest") => {
      if (!channel || busy) return;
      setBusy(true);
      try {
        const { results } = await writeRpc.current({ channel, changes: [{ pubkey, role }] });
        setNotes((current) => ({ ...current, [pubkey]: results[0] ?? { ok: false, reason: "unconfirmed", message: reasonText("unconfirmed"), gateways: [] } }));
      } catch {
        setNotes((current) => ({ ...current, [pubkey]: { ok: false, reason: "unavailable", message: reasonText("unavailable"), gateways: [] } }));
      } finally {
        setBusy(false);
        void load();
      }
    };

    if (!channel) return <SettingsCard><SettingsRow label="People" hint="This workspace is not bound to a Ghost Kitchen channel." /></SettingsCard>;
    if (!view) {
      return (
        <SettingsCard>
          <SettingsRow label="People" hint={error ? "" : "Loading…"} error={error || undefined} />
          {error ? (
            <SettingsAction label="Reload the people in this channel." actionLabel="Retry" disabled={busy}
              onPress={() => { setError(""); void load(); }} />
          ) : null}
        </SettingsCard>
      );
    }
    const roles = view.canGuest ? ROLES : ROLES.filter((role: string) => role !== "guest");
    const note = (pubkey: string) => {
      const result = notes[pubkey];
      if (!result) return null;
      return (
        <View accessibilityLiveRegion="polite" role="status" key={`note-${pubkey}`}>
          {result.ok && result.gateways.length === 0
            ? <SettingsRow label="Done" hint={`${short(pubkey)} confirmed.`} />
            : <SettingsRow label={result.ok ? "Done, but a gateway did not follow" : "Not changed"} error={result.message ?? undefined} />}
          {result.gateways.map((row) => <SettingsRow key={row.pubkey} label={`Gateway ${short(row.pubkey)}`} error={row.message} />)}
        </View>
      );
    };
    return (
      <ScrollView>
        <SettingsCard>
          <SettingsRow label={view.channel.name ?? "People"}
            hint={view.canEdit
              ? `You are ${view.role} here: you can add people, remove them and change roles.`
              : view.channel.archived ? "This channel is archived, so its people are read-only." : "You can see who is here. Owners and admins change the list."} />
          {view.canEdit && !view.canGuest && <SettingsRow label="Guests" hint={GUEST_FROM_SETUP} />}
          {view.warnings.map((text) => <SettingsRow key={text} label="Note" hint={text} />)}
        </SettingsCard>
        <SettingsCard>
          {view.people.map((person) => (
            <View key={person.pubkey}>
              {person.editable ? (
                <SettingsSelect
                  label={person.name}
                  hint={`${short(person.pubkey)} · ${person.role}`}
                  value={person.role}
                  disabled={busy}
                  onValueChange={(role: string) => { if (role && role !== person.role) void change(person.pubkey, role as "absent" | "member" | "admin" | "guest"); }}
                  options={[...(roles.includes(person.role) ? [] : [{ label: person.role, value: person.role }]),
                    ...roles.map((role: string) => ({ label: role, value: role })), { label: "Remove from channel", value: "absent" }]}
                />
              ) : (
                <SettingsRow label={person.name} hint={`${short(person.pubkey)} · ${person.role}${person.self ? " · you" : ""}`} />
              )}
              {person.gateways.map((gateway) => (
                <SettingsRow key={gateway.pubkey} label={`Gateway ${gateway.name}`} hint={`${short(gateway.pubkey)} · ${gateway.role}`}
                  error={flagText(gateway.flag) || undefined} />
              ))}
              {note(person.pubkey)}
            </View>
          ))}
          {view.strays.map((gateway) => (
            <SettingsRow key={gateway.pubkey} label={`Gateway ${gateway.name}`} hint={`${short(gateway.pubkey)} · ${gateway.role}`}
              error={flagText(gateway.flag) || undefined} />
          ))}
          {view.others.map((other) => <SettingsRow key={other.pubkey} label={other.name} hint={`${short(other.pubkey)} · ${other.role} · agent or bot`} />)}
        </SettingsCard>
        {view.canEdit && (
          <SettingsCard>
            {view.community === null
              ? <SettingsRow label="Add a person" hint="The community's people could not be loaded, so nobody can be added now." />
              : (
                <SettingsSelect
                  label="Add a person"
                  hint="Names are not unique: check the short key. They join as a member."
                  value=""
                  disabled={busy}
                  onValueChange={(pubkey: string) => { if (pubkey) void change(pubkey, "member"); }}
                  options={[{ label: view.community.length ? "Choose a person" : "No one else in this community", value: "" },
                    ...view.community.map((person) => ({ label: `${person.name} · ${short(person.pubkey)}`, value: person.pubkey }))]}
                />
              )}
            {Object.entries(notes).filter(([key]) => !view.people.some((person) => person.pubkey === key)).map(([key]) => note(key))}
          </SettingsCard>
        )}
      </ScrollView>
    );
  };
}

/** Register the panel where the host can open workspace panels. */
export function contributePeople(client: PluginClientContext, useActivity: () => ActivitySnapshot | null, useInbox: () => InboxSnapshot | null) {
  if (typeof client.addWorkspacePanel !== "function") return () => {};
  return client.addWorkspacePanel({ id: "buzz-people", title: "People", icon: "Users", Component: peoplePanel(useActivity, useInbox) });
}

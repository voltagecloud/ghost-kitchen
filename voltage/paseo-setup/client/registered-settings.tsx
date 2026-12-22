import type { HostedAccounts } from "../shared/hosted-accounts";
import { useEffect, useRef, useState } from "react";
import { View } from "react-native";
import { useRpc, type PluginSurfaceProps } from "@getpaseo/plugin/client";
import { SettingsAction, SettingsCard, SettingsInput, SettingsRow, SettingsSection, SettingsSelect, SettingsSwitch, TextInput } from "@getpaseo/plugin/client/ui";
import { agentEfforts, agentRuntimes, type AgentRuntime, type AgentEffort } from "../shared/agent-settings";
import { WorkerAccountList, type LevelUpdate } from "./hosted-accounts";
import { registeredApply, registeredList, registeredRead, registeredSettings, type RegisteredAgents, type RegisteredSettings, type RegisteredSummary } from "../shared/registered-settings";

type Theme = PluginSurfaceProps["theme"] | undefined;
type Notice = { message: string; error: boolean } | null;
/** A notice announced to screen readers; failures use the row's error text. */
function Announce({ notice, label }: { notice: Notice; label: string }) {
  if (!notice) return null;
  return <View accessibilityLiveRegion="polite">
    {notice.error ? <SettingsRow label={label} error={notice.message} /> : <SettingsRow label={notice.message} />}
  </View>;
}

/** Remount per Ghost Kitchen connection (`key`), so no list outlives its target. */
type Props = { levelUpdate?: LevelUpdate; snapshot?: HostedAccounts; orderVersions?: Record<string, number>; onAssigned?: () => void; targetRevision: string; disabled: boolean; theme?: Theme };
export function RegisteredSettingsEditor(props: Props) {
  const list = useRpc(registeredList);
  const [found, setFound] = useState<RegisteredAgents | null>(null);
  const [notice, setNotice] = useState<Notice>(null);
  const [loading, setLoading] = useState(false);
  // The open editor is reading, saving or holding an unconfirmed apply: the
  // list and the choice of agent stay as they are until it settles.
  const [editorLocked, setEditorLocked] = useState(false);
  const [agent, select] = useState("");
  const active = useRef(true), running = useRef(false);
  useEffect(() => { active.current = true; return () => { active.current = false; }; }, []);
  // The manager lists every registration this owner holds on the relay, with
  // no local journal, so agents created in Ghost Kitchen Desktop appear on a new host.
  const discover = async () => {
    if (running.current || props.disabled || editorLocked) return;
    running.current = true; setLoading(true); setNotice(null);
    try {
      const result = await list({ targetRevision: props.targetRevision });
      if (!active.current) return;
      setFound(result);
      setNotice(result.truncated ? { message: `Showing the first ${result.agents.length} registered agents.`, error: false }
        : result.agents.length ? null : { message: "No registered agents were found for your owner identity on this relay.", error: false });
    } catch {
      // Keep the last list and any open editor: a failed refresh changes nothing.
      if (active.current) setNotice({ message: "Could not list registered agents. This requires your direct owner identity and a matching manager release. Existing agents keep working.", error: true });
    } finally { running.current = false; if (active.current) setLoading(false); }
  };
  // A list skipped while setup was busy runs once setup is idle again.
  useEffect(() => { if (!found) void discover(); }, [props.disabled]);
  const agents = found?.agents ?? [];
  const selected = agents.find(a => a.agent === agent);
  const choosing = props.disabled || loading || editorLocked;
  return <SettingsSection title="Owner settings for registered agents"><SettingsCard>
    <SettingsSelect label="Registered agent" value={selected ? agent : ""} disabled={choosing}
      hint="For existing agents, including agents created in Ghost Kitchen Desktop. Your owner identity signs the change."
      options={[{ label: loading ? "Finding registered agents…" : "Choose an agent", value: "" }, ...agents.map(a => ({ label: `${a.name} (${a.agent.slice(0, 8)})`, value: a.agent }))]} onValueChange={value => { if (!editorLocked) select(value); }} />
    <SettingsAction label="Find agents registered to your owner identity on this relay." actionLabel="Refresh registered agents" disabled={choosing} onPress={() => void discover()} />
    <Announce notice={notice} label="Registered agents" />
    {selected && <Editor key={agent} targetRevision={props.targetRevision} agent={agent} name={selected.name} disabled={props.disabled} theme={props.theme} onLocked={setEditorLocked} />}
    {selected && <WorkerAccountList levelUpdate={props.levelUpdate} snapshot={props.snapshot} onAssigned={props.onAssigned} key={`accounts-${agent}-${props.orderVersions?.[agent] ?? 0}`} targetRevision={props.targetRevision} agent={agent} name={selected.name} disabled={props.disabled} />}
  </SettingsCard></SettingsSection>;
}
/** A refused apply that a retry cannot fix: the registration changed since it was read. */
const conflicted = (error: unknown) => error instanceof Error && error.message.includes("Registered settings changed");
/** The apply form: withheld stored instructions start empty and need an explicit choice. */
const draftOf = (summary: RegisteredSummary): RegisteredSettings => ({ ...summary.settings, instructions: summary.settings.instructions ?? "" });

function Editor({ targetRevision, agent, name, disabled, theme, onLocked }: { targetRevision: string; agent: string; name: string; disabled: boolean; theme: Theme; onLocked: (locked: boolean) => void }) {
  const read = useRpc(registeredRead), apply = useRpc(registeredApply);
  const [saved, setSaved] = useState<RegisteredSummary | null>(null);
  const [form, setForm] = useState<RegisteredSettings | null>(null);
  // Withheld stored instructions change only by an explicit replace (typed text) or clear (this switch).
  const [clearStored, setClearStored] = useState(false);
  const [busy, setBusy] = useState(false), [uncertain, setUncertain] = useState(false), [conflict, setConflict] = useState(false);
  const [notice, setNotice] = useState<Notice>(null);
  const [generation, setGeneration] = useState(0);
  const active = useRef(true), running = useRef(false);
  const pending = useRef<{ revision: string; settings: RegisteredSettings } | null>(null);
  useEffect(() => { active.current = true; return () => { active.current = false; onLocked(false); }; }, []);
  useEffect(() => { onLocked(busy || uncertain); }, [busy, uncertain]);
  const adopt = (result: RegisteredSummary, message: string) => {
    pending.current = null; setSaved(result); setForm(draftOf(result)); setClearStored(false);
    setUncertain(false); setConflict(false); setNotice(message ? { message, error: false } : null); setGeneration(v => v + 1);
  };
  const load = async () => {
    if (running.current || disabled) return;
    running.current = true; setBusy(true);
    try {
      const result = await read({ targetRevision, agent });
      if (active.current) adopt(result, "");
    } catch { if (active.current) setNotice({ message: "Could not read this registration. Check your owner identity, manager release, and supported stock harness. Existing agents keep working.", error: true }); }
    finally { running.current = false; if (active.current) setBusy(false); }
  };
  // A read skipped while setup was busy runs once setup is idle again.
  useEffect(() => { if (!saved) void load(); }, [disabled]);
  const withheld = saved?.recovery ?? null;
  const outgoing = form && (withheld && clearStored ? { ...form, instructions: "" } : form);
  const valid = outgoing && registeredSettings.safeParse(outgoing);
  const decided = !withheld || clearStored || (form?.instructions ?? "") !== "";
  const save = async () => {
    if (running.current || disabled || conflict || !saved || !outgoing || !valid?.success || !decided) return;
    running.current = true; setBusy(true);
    try {
      pending.current ??= { revision: saved.revision, settings: { ...outgoing } };
      const result = await apply({ targetRevision, agent, ...pending.current });
      if (active.current) adopt(result, "Settings saved and applied for new sessions. Running threads keep their current settings.");
    } catch (error) {
      if (!active.current) return;
      if (conflicted(error)) {
        pending.current = null; setUncertain(false); setConflict(true);
        setNotice({ message: "These settings changed after you read them. Read current settings, then make your changes again.", error: true });
      } else {
        setUncertain(true);
        setNotice({ message: "Apply was not confirmed. Retry sends the same settings and revision, or read current settings to discard this draft.", error: true });
      }
    } finally { running.current = false; if (active.current) setBusy(false); }
  };
  const editable = !busy && !disabled && !uncertain && !conflict;
  const edit = (patch: Partial<RegisteredSettings>) => { if (!running.current && !pending.current && editable) setForm(f => f && ({ ...f, ...patch })); };
  const instructionsEditable = editable && !(withheld && clearStored);
  const inputStyle = [{ minHeight: 96, minWidth: 280, width: "100%" as const, textAlignVertical: "top" as const, borderWidth: 1, borderRadius: 6,
    borderColor: theme?.colors.border ?? "rgba(128, 128, 128, 0.5)", paddingHorizontal: 8, paddingVertical: 6, opacity: instructionsEditable ? 1 : 0.6 },
    theme ? { color: theme.colors.foreground } : undefined];
  return <>
    <SettingsRow label="Changes affect sessions that start afterwards." hint="Other launch settings and environments are preserved. A later agent-signed redeploy replaces these settings. Custom launch commands or arguments cannot be edited here." />
    {form && <>
      <SettingsSelect<AgentRuntime> label="Registered harness" value={form.runtime} disabled={!editable} options={agentRuntimes.map(r => ({ label: r.label, value: r.id }))} onValueChange={runtime => edit({ runtime })} />
      <SettingsInput key={`model-${generation}`} label="Registered model" hint="Leave blank to clear the model override." initialValue={form.model ?? ""} disabled={!editable} onChangeText={(value: string) => edit({ model: value.slice(0, 257).trim() || null })} />
      <SettingsSelect<AgentEffort | ""> label="Registered reasoning effort" value={form.effort ?? ""} disabled={!editable} options={[{ label: "Harness default", value: "" }, ...agentEfforts.map(e => ({ label: e.label, value: e.id }))]} onValueChange={effort => edit({ effort: effort || null })} />
      {withheld && <>
        <SettingsRow label="Stored instructions are not shown." error={`The stored instructions (${withheld.stored_bytes} bytes) cannot be shown or sent by this editor. They stay unchanged until you replace them with new instructions below or clear them.`} />
        <SettingsSwitch label="Clear the stored instructions" hint="Saves with no agent instructions. Leave off to replace them with the text below." value={clearStored} disabled={!editable} onValueChange={value => { if (editable && !pending.current) setClearStored(value); }} />
      </>}
      <SettingsRow label={withheld ? "Replacement instructions" : "Registered instructions"}><TextInput accessibilityLabel={`${withheld ? "Replacement" : "Registered"} instructions for ${name}`} multiline autoCapitalize="none" autoCorrect={false} style={inputStyle} editable={instructionsEditable} value={withheld && clearStored ? "" : form.instructions} maxLength={16385} onChangeText={(instructions: string) => edit({ instructions })} /></SettingsRow>
      {valid && !valid.success && <SettingsRow label="Check the entered settings." error={valid.error.issues.map(i => i.message).join(" ")} />}
      {!decided && <SettingsRow label="Enter replacement instructions or turn on Clear the stored instructions to save." />}
      <SettingsAction label="Save the displayed settings to this existing agent registration." actionLabel={uncertain ? "Retry same apply" : "Save and apply"} disabled={busy || disabled || conflict || !valid?.success || !decided} onPress={() => void save()} />
    </>}
    <SettingsAction label="Read current registered settings and discard the draft." actionLabel="Read current settings" disabled={busy || disabled} onPress={() => void load()} />
    <Announce notice={notice} label={`Settings for ${name}`} />
  </>;
}

import { useEffect, useRef, useState } from "react";
import { View } from "react-native";
import { useRpc } from "@getpaseo/plugin/client";
import { SettingsAction, SettingsCard, SettingsRow, SettingsSection, SettingsSelect } from "@getpaseo/plugin/client/ui";
import {
  dataTierLabels, dataTiers, defaultModelPolicy, hostedList, hostedProviders, hostedRouting, hostedSetDataTier, hostedSetDefault, hostedSetLevel, hostedSetMode, providerLabel, workerAssign,
  type DataTier, type HostedAccounts, type HostedProvider, type OwnerDefault, type RoutingPreview, type RoutingRow, type WorkerAccounts,
} from "../shared/hosted-accounts";
import { Announce, message, useOnce, type Notice } from "./hosted-accounts";
import { ModelPolicyEditor, ModelSummary } from "./model-policy";
import { PoolOrder } from "./pool-order";

/** Where a subscription is connected: on the remote hosted instance, never copied from this device. */
const CONNECT = "On the remote hosted instance, open Ghost Kitchen Setup → Accounts, choose your provider, select Add account and complete sign-in. Setup never copies credentials from this device.";

/** Why an agent keeps its developer profile, by the manager's reason code. */
const reasons: Record<string, string> = {
  routing_off: "Work account routing is off on this Sandbox manager.",
  routing_disabled: "Work account routing is off on this Sandbox manager, so this agent's launches stop. Choose Developer profile to run it on the Hosted daemon credential.",
  worker_off: "You set this agent to its developer profile.",
  owner_off: "Your default is the developer profile.",
  cleared_list: "Review: an earlier Ghost Kitchen Setup cleared this agent's custom list. It keeps its developer profile until you choose.",
  shared: "Ineligible for automatic routing because it answers other people. Subscriptions serve only you. You can still start a thread and delegate between your own shared agents.",
  private_worker: "It is a pilot worker that the operator manages.",
  no_subscription_harness: "Its harness uses no subscription that hosted agents can route.",
  provider_unsupported: "Hosted agents cannot run on this provider's subscription yet.",
  no_connected_account: `Eligible for automatic routing. No work account is connected. We recommend connecting a subscription for new threads. ${CONNECT}`,
  no_ready_account: `None of your accounts it can use is ready, so its launches stop until one is. ${CONNECT} Or choose the developer profile.`,
  data_tier_denied: "None of your ready accounts is cleared for this agent's data sensitivity tier. Raise an account's tier in Accounts or lower this agent's tier below.",
};
const explain = (reason: string | undefined) => reason ? reasons[reason] ?? `Reason: ${reason}.` : undefined;

type Choice = "default" | "auto" | "off";
const choiceLabels: Record<Choice, string> = { default: "Follow my default", auto: "Use all ready accounts", off: "Developer profile" };
const defaultLabels: Record<OwnerDefault, string> = { auto: "Use all ready accounts", off: "Developer profile" };
const levelLabels: Record<string, string> = { standard: "Standard", deep: "Deep" };

/** Recommend routed work accounts only where the agent could use one and the owner has not chosen otherwise. */
function recommend(row: RoutingRow, ready: number, routingOff: boolean) {
  if (routingOff || row.uses !== "developer" || row.setting === "off") return undefined;
  if (row.reason === "owner_off" || row.reason === "cleared_list") return ready > 0
    ? "Recommended: review your work accounts and choose Use all ready accounts. Nothing changes until you apply it."
    : `Recommended: connect a work account, then use all ready accounts. ${CONNECT}`;
  return undefined;
}

function summary(row: RoutingRow, accounts: HostedAccounts | null, expanded: boolean) {
  const named = row.accounts.map(id => accounts?.accounts.find(a => a.id === id)?.alias ?? `account ${id.slice(3, 11)}`);
  if (row.uses === "unknown") return "assignment unavailable · refresh routing";
  if (row.uses === "custom" && !expanded && named.length > 1) return `custom order · ${named.length} accounts`;
  if (row.uses === "custom") return named.length ? `custom order: ${named.join(", ")}` : "pinned provider";
  if (row.uses === "developer") return "developer profile";
  if (!row.provider) return named.length ? `your ready accounts, any provider: ${expanded || named.length === 1 ? named.join(", ") : named.length}` : "your ready accounts (none ready)";
  const provider = providerLabel(row.provider);
  return named.length ? `all ready ${provider} accounts: ${expanded || named.length === 1 ? named.join(", ") : named.length}` : `all ready ${provider} accounts (none ready)`;
}

/**
 * Ghost Kitchen Setup → Routing & personas.
 * Combines:
 * - Automatic routing default & Personas (level `standard`/`deep`, Automatic vs pinned account/provider)
 * - Pool order (priority tiers via gateway-allowed `pool`)
 * - Defaults (provider × `standard`/`deep` model & effort via gateway-allowed `set_model_policy`)
 */
export function AutomaticRouting({ targetRevision, disabled, snapshot, onRead, onModeChanged, onLevelSaved, refreshRevision = 0 }: {
  refreshRevision?: number;
  onLevelSaved?: (worker: WorkerAccounts, previousRevision: string) => void;
  targetRevision: string; disabled: boolean; snapshot?: HostedAccounts;
  onRead?: (store: HostedAccounts) => void; onModeChanged?: (agent: string) => void;
}) {
  const list = useRpc(hostedList), routing = useRpc(hostedRouting);
  const setDefault = useRpc(hostedSetDefault), setMode = useRpc(hostedSetMode);
  const setLevel = useRpc(hostedSetLevel), setDataTier = useRpc(hostedSetDataTier), assign = useRpc(workerAssign);
  const [accounts, setAccounts] = useState<HostedAccounts | null>(null);
  const [reviewed, setReviewed] = useState(snapshot);
  const [lastPreview, setLastPreview] = useState<RoutingPreview | null>(null);
  const [failed, setFailed] = useState(false);
  const preview = failed ? null : lastPreview;
  const [selected, selectAgent] = useState("");
  const [editing, setEditing] = useState(false);
  const [poolOpen, setPoolOpen] = useState(false);
  const [defaultsOpen, setDefaultsOpen] = useState(false);
  const [defaultDraft, setDefaultDraft] = useState<OwnerDefault | null>(null);
  const [drafts, setDrafts] = useState<Record<string, Choice>>({});
  const [pinDrafts, setPinDrafts] = useState<Record<string, string>>({});
  const [levelDrafts, setLevelDrafts] = useState<Record<string, string>>({});
  const [tierDrafts, setTierDrafts] = useState<Record<string, DataTier | "">>({});
  const [notice, setNotice] = useState<Notice>(null);
  const { busy, perform, active } = useOnce();

  // A successful write can outlive several failed attempts to confirm the new preview.
  type SavedField = { agent: string; field: "mode" | "level" | "data_tier" };
  const pending = useRef<SavedField | null>(null);
  const read = async (saved?: SavedField) => {
    if (saved) pending.current = saved;
    let store: HostedAccounts;
    try {
      store = !accounts && !failed && snapshot ? snapshot : await list({ targetRevision });
    } catch {
      if (active.current) {
        setFailed(true);
        setNotice({ message: "Could not read accounts. Refresh routing to retry.", error: true });
      }
      return false;
    }
    if (!active.current) return;

    try {
      const result = await routing({ targetRevision });
      if (!active.current) return;
      setAccounts(store);
      if (store !== snapshot) onRead?.(store);
      setReviewed(onRead ? store : snapshot);
      if (result.default_revision !== lastPreview?.default_revision) setDefaultDraft(null);
      const previous = new Map(lastPreview?.workers.map(row => [row.agent, row] as const));
      const retained: Record<string, Choice> = {};
      const retainedLevels: Record<string, string> = {};
      const retainedTiers: Record<string, DataTier | ""> = {};
      for (const row of result.workers) {
        const base = previous.get(row.agent);
        if (!base) continue;
        const written = pending.current?.agent === row.agent ? pending.current.field : undefined;
        const sameMode = base.setting === row.setting && (base.setting !== "custom" ||
          (base.provider === row.provider && JSON.stringify(base.accounts) === JSON.stringify(row.accounts)));
        const draft = drafts[row.agent];
        if (draft && sameMode && written !== "mode") retained[row.agent] = draft;
        const levelDraft = levelDrafts[row.agent];
        if (levelDraft !== undefined && base.level === row.level && written !== "level") retainedLevels[row.agent] = levelDraft;
        const tierDraft = tierDrafts[row.agent];
        if (tierDraft !== undefined && base.data_tier === row.data_tier && written !== "data_tier") retainedTiers[row.agent] = tierDraft;
      }
      pending.current = null;
      setDrafts(retained);
      setLevelDrafts(retainedLevels);
      setTierDrafts(retainedTiers);
      setLastPreview(result); setFailed(false); setNotice(null);
      return true;
    } catch {
      if (!active.current) return;
      setFailed(true);
      setNotice({ message: "Could not read automatic routing. Refresh routing to retry.", error: true });
    }
  };
  const load = () => perform(async () => { await read(); }, () => setNotice({ message: "Refresh routing to retry.", error: true }));
  const requested = useRef<number | null>(null);
  useEffect(() => {
    if (disabled || busy || requested.current === refreshRevision) return;
    requested.current = refreshRevision;
    void load();
  }, [disabled, busy, refreshRevision]);

  if (!accounts?.enabled && !preview && !notice) return null;
  const routingOff = accounts?.enabled === false;
  const locked = busy || disabled || !preview || reviewed !== snapshot;
  const ownerChoice = defaultDraft ?? preview?.default ?? "auto";
  const readyAccounts = (accounts?.accounts ?? []).filter(a => a.status === "ready" && !a.cleanup_pending);

  const handleStoreUpdated = (next: HostedAccounts) => {
    setAccounts(next);
    onRead?.(next);
    setReviewed(onRead ? next : snapshot);
  };

  return <SettingsSection title="Routing & personas"><SettingsCard>
    {routingOff && preview && <SettingsRow label="Work account routing is off on this Sandbox manager. Agents that used your accounts stop instead of switching billing. Choose Developer profile for an agent to keep it running." />}
    {busy && !preview && <SettingsRow label="Checking agent assignments…" />}
    {!busy && !preview && routingOff && <SettingsRow label="Routing is off. Refresh routing to check whether you can move stopped agents to Developer profile." />}
    {!busy && !preview && !routingOff && <SettingsRow label="Agent assignments unavailable. Refresh routing to retry."
      hint="Check the manager connection. An older manager cannot route agents automatically yet. Check the saved order in Agent accounts on the hosted daemon or registered agent settings on your personal host. A confirmed empty order uses the developer profile." />}
    {preview && reviewed !== snapshot && <SettingsRow label="Accounts changed. Refresh routing to check assignments."
      hint="Choose Refresh routing below to preview how updated accounts assign to your agents." />}
    {preview && reviewed === snapshot && <View>
      <SettingsAction label={routingOff ? "Change stopped agents to Developer profile" : `New threads · Default: ${defaultLabels[preview.default]}`}
        hint={!routingOff && preview.workers.length > 0
          ? `${preview.workers.filter(w => w.uses === "auto").length} of ${preview.workers.length} agent${preview.workers.length === 1 ? "" : "s"} currently use all ready accounts.`
          : undefined}
        actionLabel={editing ? "Hide routing settings" : "Edit routing"} disabled={locked} onPress={() => setEditing(value => !value)} />
      {editing && <>
      <SettingsSelect<OwnerDefault> label="Default for agents without their own setting" value={ownerChoice} disabled={locked || routingOff}
        options={(["auto", "off"] as const).map(value => ({ value, label: `${defaultLabels[value]}${!routingOff && value === "auto" ? " (recommended)" : ""}` }))}
        onValueChange={value => setDefaultDraft(value)} />
      <SettingsAction label={`Save the default: ${defaultLabels[ownerChoice]}. New and existing agents that follow it change at their next thread.`}
        actionLabel="Save default" disabled={locked || routingOff || ownerChoice === preview.default}
        onPress={() => !locked && !routingOff && ownerChoice !== preview.default && void perform(async () => {
          await setDefault({ targetRevision, revision: preview.default_revision, default: ownerChoice });
          if (!active.current) return;
          if (await read() && active.current) setNotice({ message: `Default saved: ${defaultLabels[ownerChoice]}.`, error: false });
        }, error => setNotice({ message: message(error, "Could not save the default."), error: true }))} />
      </>}

    </View>}
    {accounts && !routingOff && <View>
        <ModelSummary accounts={accounts} />
        <SettingsAction
          label="Routed models and effort"
          hint="Ready accounts need no new credentials. An account-specific model or effort takes precedence. Developer profile keys are managed separately."
          actionLabel={defaultsOpen ? "Hide model defaults" : "Edit model defaults"}
          disabled={locked}
          onPress={() => setDefaultsOpen(v => !v)}
        />
        <ModelPolicyEditor open={defaultsOpen}
          accounts={accounts}
          targetRevision={targetRevision}
          locked={locked}
          perform={perform}
          active={active}
          onUpdated={handleStoreUpdated}
        />
        <SettingsAction
          label="Advanced · Account priority"
          hint={accounts.pool?.tiers?.length
            ? `${accounts.pool.tiers.length} priority tier${accounts.pool.tiers.length === 1 ? "" : "s"} configured.`
            : "Default rotation across all ready accounts."}
          actionLabel={poolOpen ? "Hide pool order" : "Edit pool order"}
          disabled={locked}
          onPress={() => setPoolOpen(v => !v)}
        />
        <PoolOrder open={poolOpen}
          accounts={accounts}
          targetRevision={targetRevision}
          locked={locked}
          perform={perform}
          active={active}
          onUpdated={handleStoreUpdated}
        />
    </View>}
    {preview && reviewed === snapshot && <View>
      {preview.workers.length === 0 && <SettingsRow label="No agents are registered yet. New agents follow your default." />}
      {preview.workers.length > 0 && <SettingsRow label="Agent models and accounts"
        hint="Save level, routing and pins separately. Routing changes affect new threads. Existing pins stay in place. Model changes apply on the next launch." />}
      {preview.workers.map(row => {
        const name = preview.workers.some(other => other.agent !== row.agent && other.name === row.name)
          ? `${row.name} (${row.agent.slice(0, 8)})` : row.name;
        const expanded = selected === row.agent;
        const current: Choice | "custom" = row.setting;
        const draft = drafts[row.agent] ?? (current === "custom" ? null : current);
        const choice = routingOff && draft !== "off" ? null : draft;
        const currentLevel = row.level ?? "";
        const policy = accounts?.model_policy ?? defaultModelPolicy;
        const inherited = accounts?.model_policy?.default_level;
        const displayLevel = (value: string) => Object.hasOwn(levelLabels, value) ? levelLabels[value] : value;
        const inheritLabel = inherited ? displayLevel(inherited) : "agent or provider default";
        const effective = currentLevel
          ? displayLevel(Object.hasOwn(policy.levels, currentLevel) ? currentLevel : policy.default_level)
          : inheritLabel;
        const levelChoice = levelDrafts[row.agent] ?? currentLevel;
        const currentTier: DataTier | "" = row.data_tier ?? "";
        const tierChoice: DataTier | "" = tierDrafts[row.agent] ?? currentTier;
        const pinChoice = pinDrafts[row.agent] ?? "";
        return <View key={row.agent}>
          <SettingsAction actionLabel={expanded ? "Close editor" : `Edit ${name}`} disabled={locked}
            onPress={() => selectAgent(expanded ? "" : row.agent)}
            label={`${name}: ${summary(row, accounts, expanded)}${row.review ? " (review)" : ""}`}
            hint={[
              `${effective} (${currentLevel ? "override" : "inherited"}) · ${current === "default" ? "default routing" : "routing override"}${currentTier ? ` · ${dataTierLabels[currentTier]}` : ""}.`,
              currentLevel && !Object.hasOwn(policy.levels, currentLevel) ? `Saved level ${currentLevel} is missing. Using the policy default.` : undefined,
              levelChoice !== currentLevel || tierChoice !== currentTier || (choice && choice !== current) || pinChoice ? "Unsaved changes." : undefined,
              current === "custom" ? "Custom order. Edit it in the agent's account list, or replace it below." : undefined,
              explain(row.reason),
              recommend(row, readyAccounts.length, routingOff),
            ].filter(Boolean).join(" ") || undefined}
          />
          {expanded && <>
            <SettingsSelect<string>
              label={`Level for ${name}`}
              value={levelChoice}
              disabled={locked || routingOff}
              options={[
                { value: "", label: `Inherit (${inheritLabel})` },
                ...(currentLevel && !["standard", "deep"].includes(currentLevel) ? [{ value: currentLevel, label: currentLevel }] : []),
                { value: "standard", label: "Standard" },
                { value: "deep", label: "Deep" },
              ]}
              onValueChange={value => setLevelDrafts(all => ({ ...all, [row.agent]: value }))}
            />
            <SettingsAction
              label={`Set ${name} to ${levelChoice ? displayLevel(levelChoice) : "inherited"} level.`}
              actionLabel={`Save level for ${name}`}
              disabled={locked || routingOff || levelChoice === currentLevel}
              onPress={() => !locked && !routingOff && levelChoice !== currentLevel && void perform(async () => {
                const worker = await setLevel({
                  targetRevision,
                  agent: row.agent,
                  revision: row.revision,
                  level: levelChoice || null,
                });
                if (active.current) onLevelSaved?.(worker, row.revision);
                const refreshed = active.current && await read({ agent: row.agent, field: "level" });
                if (refreshed && active.current) setNotice({ message: `${name}: ${levelChoice ? displayLevel(levelChoice) : "inherited"} level saved.`, error: false });
              }, error => setNotice({ message: message(error, `Could not update level for ${name}.`), error: true }))}
            />
            <SettingsSelect<DataTier | "">
              label={`Data sensitivity tier for ${name}`}
              value={tierChoice}
              disabled={locked || routingOff}
              options={[
                { value: "", label: "Default (Private repos)" },
                ...dataTiers.map(tier => ({ value: tier, label: dataTierLabels[tier] })),
              ]}
              onValueChange={value => setTierDrafts(all => ({ ...all, [row.agent]: value }))}
            />
            <SettingsAction
              label={`Require ${tierChoice ? dataTierLabels[tierChoice].toLowerCase() : "private repos (default)"} clearance for ${name}.`}
              actionLabel={`Save data tier for ${name}`}
              disabled={locked || routingOff || tierChoice === currentTier}
              onPress={() => !locked && !routingOff && tierChoice !== currentTier && void perform(async () => {
                const worker = await setDataTier({
                  targetRevision,
                  agent: row.agent,
                  revision: row.revision,
                  data_tier: tierChoice || null,
                });
                if (active.current) onLevelSaved?.(worker, row.revision);
                const refreshed = active.current && await read({ agent: row.agent, field: "data_tier" });
                if (refreshed && active.current) setNotice({ message: `${name}: ${tierChoice ? dataTierLabels[tierChoice] : "default (private)"} data tier saved.`, error: false });
              }, error => setNotice({ message: message(error, `Could not update data tier for ${name}.`), error: true }))}
            />
            <SettingsSelect<Choice | ""> label={`Routing for ${name}`} value={choice ?? ""} disabled={locked}
              options={[...(current === "custom" ? [{ value: "" as const, label: "Custom order (current)" }] : []),
                ...(routingOff ? ["off"] as const : ["default", "auto", "off"] as const).map(value => ({ value, label: value === "default"
                  ? `${choiceLabels.default} (${defaultLabels[preview.default].toLowerCase()})` : choiceLabels[value] }))]}
              onValueChange={value => value && setDrafts(all => ({ ...all, [row.agent]: value }))} />
            <SettingsAction label={choice && choice !== current
              ? `Apply ${choiceLabels[choice].toLowerCase()} to ${name}${current === "custom" ? ". This replaces its custom order" : ""}. Threads already pinned keep their account.`
              : `Choose a routing setting for ${name} to apply it.`}
              actionLabel={`Apply to ${name}`} disabled={locked || !choice || choice === current}
              onPress={() => !locked && choice && choice !== current && void perform(async () => {
                await setMode({ targetRevision, agent: row.agent, revision: row.revision, mode: choice });
                const refreshed = active.current && await read({ agent: row.agent, field: "mode" });
                if (active.current) onModeChanged?.(row.agent);
                if (refreshed && active.current) setNotice({ message: `${name}: ${choiceLabels[choice]} saved.`, error: false });
              }, error => setNotice({ message: message(error, `Could not change ${name}.`), error: true }))} />
            {!routingOff && (readyAccounts.length > 0) && <>
              <SettingsSelect<string>
                label={`Pin ${name} to an account or provider`}
                value={pinChoice}
                disabled={locked}
                options={[
                  { value: "", label: "Automatic (no pin)" },
                  ...hostedProviders.map(([id, label]) => ({ value: `provider:${id}`, label: `Any ${label} account` })),
                  ...readyAccounts.map(a => ({ value: `account:${a.id}`, label: `${providerLabel(a.provider)} · ${a.alias}` })),
                ]}
                onValueChange={value => setPinDrafts(all => ({ ...all, [row.agent]: value }))}
              />
              <SettingsAction
                label={`Pin ${name} to the selected account or provider.`}
                actionLabel={`Pin ${name}`}
                disabled={locked || !pinChoice}
                onPress={() => !locked && pinChoice && void perform(async () => {
                  const routes = pinChoice.startsWith("provider:")
                    ? [{ select: { provider: pinChoice.slice("provider:".length) as HostedProvider } }]
                    : (() => {
                      const account = readyAccounts.find(a => a.id === pinChoice.slice("account:".length));
                      return account ? [{ provider: account.provider as HostedProvider, account: account.id }] : [];
                    })();
                  if (!routes.length) return;
                  await assign({ targetRevision, agent: row.agent, revision: row.revision, routes });
                  setPinDrafts(all => { const next = { ...all }; delete next[row.agent]; return next; });
                  const refreshed = active.current && await read({ agent: row.agent, field: "mode" });
                  if (active.current) onModeChanged?.(row.agent);
                  if (refreshed && active.current) setNotice({ message: `${name} pinned.`, error: false });
                }, error => setNotice({ message: message(error, `Could not pin ${name}.`), error: true }))}
              />
            </>}
          </>}
        </View>;
      })}
      {preview.workers_truncated && <SettingsRow label="Only the first 64 agents are listed." />}
    </View>}
    <SettingsAction label="Read automatic routing again." actionLabel="Refresh routing" disabled={busy || disabled} onPress={() => void load()} />
    <Announce notice={notice} label="Routing & personas" />
  </SettingsCard></SettingsSection>;
}

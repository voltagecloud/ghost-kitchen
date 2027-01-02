import { useEffect, useRef, useState } from "react";
import { View } from "react-native";
import { useRpc, type PluginSurfaceProps } from "@getpaseo/plugin/client";
import { SettingsAction, SettingsCard, SettingsInput, SettingsRow, SettingsSection, SettingsSelect } from "@getpaseo/plugin/client/ui";
import {
  accountAlias, accountRoutes, dataTierLabels, dataTiers, defaultAccountDataTier, hostedConnect, hostedDiscard, hostedList, hostedRoster, hostedProviders, hostedRename, hostedRevoke, hostedSetAccountTier,
  maxRoutes, providerLabel, isAccountRoute, workerAssign, workerShow,
  type AccountRoute, type DataTier, type HostedAccount, type HostedAccounts, type HostedProvider, type WorkerAccounts,
} from "../shared/hosted-accounts";
import { browserProviders, providerConnect, type ConnectReply } from "../shared/provider-connect";
import { formatExpiryDate, ProviderConnect } from "./provider-connect";

export type Notice = { message: string; error: boolean } | null;
export function Announce({ notice, label }: { notice: Notice; label: string }) {
  if (!notice) return null;
  return <View accessibilityLiveRegion="polite">
    {notice.error ? <SettingsRow label={label} error={notice.message} /> : <SettingsRow label={notice.message} />}
  </View>;
}

export type AccountLiveMark = { exhausted_until?: number; needs_signin?: boolean };

function formatResetTime(unixSeconds: number): string {
  return new Date(unixSeconds * 1000).toISOString().replace("T", " ").slice(0, 16) + " UTC";
}

/** Human-readable live status for one account row. */
export function liveAccountStatus(
  account: HostedAccount,
  mark?: AccountLiveMark,
  signingIn = false,
  nowSec = Math.floor(Date.now() / 1000),
): string {
  if (signingIn) return "Signing in";
  if (account.cleanup_pending) return "revoked; its sessions or sign-in are not cleaned up yet, finish revoking to retry";
  if (account.status === "revoked") return "Revoked";
  if (account.status === "on_hold") return "On hold";
  if (account.status === "pending" || mark?.needs_signin) return "Needs sign-in";
  if (account.token_expires_at !== undefined && account.token_expires_at <= nowSec) return "Needs sign-in";
  if (mark?.exhausted_until !== undefined && mark.exhausted_until > nowSec) {
    return `Exhausted until ${formatResetTime(mark.exhausted_until)}`;
  }
  return "Ready";
}

const describe = (account: HostedAccount | undefined, id: string, mark?: AccountLiveMark, signingIn = false) => account
  ? `${providerLabel(account.provider)} · ${account.alias} (${liveAccountStatus(account, mark, signingIn)})`
  : `Unknown account ${id.slice(3, 11)}`;

export const message = (error: unknown, fallback: string) => error instanceof Error && error.message ? error.message : fallback;

/**
 * One owner request at a time; results are dropped after unmount. A
 * background read (`poll`) never takes an owner action's place: an action
 * pressed during a read waits for it, and a read due during an action or
 * a waiting action is skipped.
 */
export function useOnce() {
  const active = useRef(true), running = useRef(false), waiting = useRef(false);
  const reading = useRef<Promise<void> | null>(null);
  const [busy, setBusy] = useState(false);
  useEffect(() => { active.current = true; return () => { active.current = false; }; }, []);
  const perform = async (action: () => Promise<void>, failed: (error: unknown) => void) => {
    if (running.current || waiting.current) return;
    waiting.current = true; setBusy(true);
    while (reading.current) await reading.current;
    waiting.current = false; running.current = true;
    try { if (active.current) await action(); } catch (error) { if (active.current) failed(error); }
    finally { running.current = false; if (active.current) setBusy(false); }
  };
  const poll = async (action: () => Promise<void>, failed: (error: unknown) => void) => {
    if (running.current || waiting.current || reading.current) return failed(undefined);
    const read = (async () => {
      try { await action(); } catch (error) { if (active.current) failed(error); }
    })();
    reading.current = read.finally(() => { reading.current = null; });
    await reading.current;
  };
  return { busy, perform, poll, active };
}

type Theme = PluginSurfaceProps["theme"];

function namesakes(accounts: HostedAccount[], name: string) {
  return accounts.filter(a => a.status !== "revoked" && a.alias.toLowerCase() === name.toLowerCase());
}

function RenameAccount({ account, name, locked, save }: {
  account: HostedAccount; name: string; locked: boolean; save: (alias: string) => void;
}) {
  const [value, setValue] = useState("");
  const [fieldKey, setFieldKey] = useState(0);
  const trimmed = value.trim();
  const valid = accountAlias.safeParse(trimmed);
  const unchanged = valid.success && valid.data === account.alias;
  return <>
    <SettingsInput key={`rename-${account.id}-${fieldKey}`} label={`Rename ${name}`} initialValue="" disabled={locked}
      onChangeText={setValue}
      hint="Display name only. Account IDs and pinned threads stay the same." />
    {!!value && !valid.success && <SettingsRow label="Check the new name." error={valid.error?.issues[0]?.message} />}
    <SettingsAction label={`Save new display name for ${name}.`} actionLabel={`Save name for ${name}`}
      disabled={locked || !valid.success || unchanged}
      onPress={() => {
        if (locked || !valid.success || unchanged) return;
        const next = valid.data;
        setValue(""); setFieldKey(v => v + 1);
        save(next);
      }} />
  </>;
}

function AccountDataTier({ account, name, locked, save }: {
  account: HostedAccount; name: string; locked: boolean; save: (tier: DataTier | null) => void;
}) {
  const current = account.max_data_tier ?? "";
  const [choice, setChoice] = useState<DataTier | "">(current);
  useEffect(() => { setChoice(account.max_data_tier ?? ""); }, [account.max_data_tier]);
  const defaultTier = defaultAccountDataTier(account.provider);
  const effectiveLabel = dataTierLabels[choice || defaultTier];
  return <>
    <SettingsSelect<DataTier | "">
      label={`Data tier clearance for ${name}`}
      value={choice}
      disabled={locked}
      options={[
        { value: "", label: `Provider default (${dataTierLabels[defaultTier]})` },
        ...dataTiers.map(tier => ({ value: tier, label: dataTierLabels[tier] })),
      ]}
      onValueChange={setChoice}
    />
    <SettingsAction
      label={`Clear ${name} up to ${effectiveLabel.toLowerCase()}.`}
      actionLabel={`Save data tier for ${name}`}
      disabled={locked || choice === current}
      onPress={() => {
        if (locked || choice === current) return;
        save(choice || null);
      }}
    />
  </>;
}

/** Shown with no ready subscription. It does not claim anything about those credentials. */
export const noSubscriptionsHint =
  " Agents on the Developer profile can use model credentials you enroll separately. Whether those credentials are present or valid is not checked here, so this does not mean your agents are unusable.";

/**
 * Ghost Kitchen Setup → Accounts: the owner's hosted accounts across all 4
 * providers (Claude, ChatGPT/Codex, Gemini, Grok) with one-click inline sign-in,
 * live status, Rename, Discard (pending), and owner-only Revoke.
 */
export function HostedWorkAccounts({ targetRevision, disabled, hosted = false, liveMarks, onSnapshot, onAccountsChanged, children }: {
  targetRevision: string; disabled: boolean; hosted?: boolean; theme?: Theme;
  liveMarks?: Record<string, AccountLiveMark>;
  onSnapshot?: (value: { targetRevision: string; store: HostedAccounts }) => void;
  onAccountsChanged?: () => void;
  children?: (store: HostedAccounts, update: (next: HostedAccounts) => void) => React.ReactNode;
}) {
  const list = useRpc(hostedList), connect = useRpc(hostedConnect);
  const rename = useRpc(hostedRename), setAccountTier = useRpc(hostedSetAccountTier), discard = useRpc(hostedDiscard), revoke = useRpc(hostedRevoke), signin = useRpc(providerConnect);
  const [store, setStore] = useState<HostedAccounts | null>(null);
  const [signingInIds, setSigningInIds] = useState<ReadonlySet<string>>(new Set());
  const [provider, setProvider] = useState<HostedProvider>("claude");
  const [alias, setAlias] = useState(""), [generation, setGeneration] = useState(0);
  const [notice, setNotice] = useState<Notice>(null);
  const [expanded, setExpanded] = useState<ReadonlySet<string>>(new Set());
  const [confirmRevoke, setConfirmRevoke] = useState<string | null>(null);
  const [newest, setNewest] = useState<string>();
  const [started, setStarted] = useState<Record<string, ConnectReply>>({});
  // Accounts whose sign-in/renew just completed locally; drops stale external
  // `needs_signin` marks immediately until the next fresh roster read arrives.
  const [clearedSigninMarks, setClearedSigninMarks] = useState<ReadonlySet<string>>(new Set());
  const { busy, perform, poll, active } = useOnce();
  useEffect(() => { setConfirmRevoke(null); setClearedSigninMarks(new Set()); }, [targetRevision]);
  useEffect(() => { setClearedSigninMarks(new Set()); }, [liveMarks]);

  const load = () => perform(async () => {
    setConfirmRevoke(null);
    const result = await list({ targetRevision });
    if (!active.current) return;
    setStore(result);
    setNotice(null);
  }, () => setNotice({ message: "Could not read accounts. Refresh accounts to retry.", error: true }));

  useEffect(() => {
    if (store) onSnapshot?.({ targetRevision, store });
  }, [store, targetRevision, onSnapshot]);

  // Inside a running request: read the accounts again without a second lock.
  const refresh = async () => {
    const result = await list({ targetRevision });
    if (!active.current) return;
    setStore(result);
  };
  const keepOpen = (id: string) => setExpanded(current => current.has(id) ? current : new Set([...current, id]));
  const refreshAfterChange = (id: string) => async () => {
    keepOpen(id);
    setClearedSigninMarks(current => current.has(id) ? current : new Set([...current, id]));
    await refresh();
    if (active.current) onAccountsChanged?.();
  };
  useEffect(() => { if (!store && !disabled) void load(); }, [disabled]);

  if (!store) return notice && <SettingsSection title="Accounts"><SettingsCard>
    <Announce notice={notice} label="Accounts" />
    <SettingsAction label="Try loading your accounts again." actionLabel="Refresh accounts" disabled={busy || disabled} onPress={() => void load()} />
  </SettingsCard></SettingsSection>;

  const update = (next: HostedAccounts) => setStore(current => current === store ? next : current);
  const parsed = alias === "" ? null : accountAlias.safeParse(alias);
  const locked = busy || disabled;
  const toggleExpand = (id: string, currentlyOpen: boolean) => {
    setExpanded(current => {
      const next = new Set(current);
      if (currentlyOpen) next.delete(id);
      else next.add(id);
      return next;
    });
    if (confirmRevoke === id) setConfirmRevoke(null);
  };
  const setRowSigningIn = (id: string) => (live: boolean) => {
    setSigningInIds(current => {
      if (current.has(id) === live) return current;
      const next = new Set(current);
      if (live) next.add(id); else next.delete(id);
      return next;
    });
  };

  // Keep the newest account beside Add account, even with a long list.
  const first = store.accounts.find(a => a.id === newest);
  const rows = first ? [first, ...store.accounts.filter(a => a !== first)] : store.accounts;
  const ready = store.accounts.filter(account => account.status === "ready" && !account.cleanup_pending);

  const executeRevoke = (account: HostedAccount) => void perform(async () => {
    setConfirmRevoke(null);
    const result = await revoke({ targetRevision, revision: store.revision, account: account.id });
    if (!active.current) return;
    setStore(result);
    onAccountsChanged?.();
    setNotice({ message: `${account.alias} is revoked. Its running sessions ended, and their uncheckpointed work is lost. Threads pinned to it stop at their next launch. Agents that use all ready accounts move to your other ready accounts. When none is left, their new threads stop until you connect an account or choose Developer profile for them.`, error: false });
  }, error => {
    setNotice({ message: message(error, "Could not revoke the account."), error: true });
    void refresh().catch(() => undefined);
  });

  const executeDiscard = (account: HostedAccount) => void perform(async () => {
    const result = await discard({ targetRevision, revision: store.revision, account: account.id });
    if (!active.current) return;
    setStore(result);
    setStarted(current => { const next = { ...current }; delete next[account.id]; return next; });
    if (newest === account.id) setNewest(undefined);
    onAccountsChanged?.();
    setNotice({ message: `${account.alias} was discarded.`, error: false });
  }, error => {
    setNotice({ message: message(error, "Could not discard the account. Refresh accounts and retry."), error: true });
    void refresh().catch(() => undefined);
  });

  return <>{store.enabled && <SettingsSection title="Accounts"><SettingsCard>
    <SettingsRow label={ready.length ? `Ready · ${ready.map(account => account.alias).join(", ")}` : "No subscriptions ready yet"}
      hint={ready.length ? "Use these accounts in Routing & personas without signing in again. Add account connects another subscription." : `Sign in once to use Claude Code, Codex, Gemini, or Grok with both your routed agents and your hosted Paseo personal assistant. Hosted Gemini requires a Voltage Google account.${noSubscriptionsHint}`} />
    <SettingsSelect<HostedProvider> label="Provider" value={provider} disabled={locked}
      options={hostedProviders.map(([value, label]) => ({ value, label }))} onValueChange={setProvider} />
    <SettingsInput key={`alias-${generation}`} label="Account name" initialValue="" disabled={locked}
      hint="Optional. Without one, the account takes its provider name or the email it signs in with."
      error={parsed && !parsed.success ? parsed.error.issues[0]?.message : undefined}
      onChangeText={setAlias} />
    <SettingsAction
      label={`Add a ${providerLabel(provider)} account and start sign-in.`}
      actionLabel="Add account"
      disabled={locked || (parsed !== null && !parsed.success)}
      onPress={() => !locked && (!parsed || parsed.success) && void perform(async () => {
        const known = new Set(store.accounts.map(a => a.id));
        const result = await connect({ targetRevision, revision: store.revision, provider, ...(parsed ? { alias: parsed.data } : {}) });
        if (!active.current) return;
        const added = result.accounts.find(a => !known.has(a.id));
        // The account is stored; a sign-in that fails to start leaves it with Sign in to retry.
        let reply: ConnectReply | null = null, failure: unknown = null;
        if (added && browserProviders.includes(provider)) {
          try { reply = await signin({ targetRevision, account: added.id, provider }); } catch (error) { failure = error; }
        }
        if (!active.current) return;
        if (added && reply) setStarted(current => ({ ...current, [added.id]: reply }));
        setNewest(added?.id);
        setStore(result); setAlias(""); setGeneration(v => v + 1);
        setNotice(null);
        if (failure) setNotice({ message: `${added?.alias} was added. ${message(failure, "Its sign-in did not start.")} Select Sign in to retry.`, error: true });
      }, error => setNotice({ message: message(error, "Could not add the account."), error: true }))} />
    {!rows.length && <SettingsRow label="No accounts yet." />}
    <SettingsAction label="Read the accounts again." actionLabel="Refresh accounts" disabled={locked} onPress={() => void load()} />
    <Announce notice={notice} label="Accounts" />
  </SettingsCard>
    {rows.map(account => {
      const matches = namesakes(store.accounts, account.alias).filter(a => a.id !== account.id);
      const name = matches.length && account.status !== "revoked" ? `${account.alias} · ${account.id.slice(3, 11)}` : account.alias;
      const external = liveMarks?.[account.id];
      const mark = {
        exhausted_until: external?.exhausted_until ?? account.exhausted_until,
        needs_signin: clearedSigninMarks.has(account.id)
          ? account.needs_signin
          : (external?.needs_signin ?? account.needs_signin),
      };
      const liveSigningIn = signingInIds.has(account.id);
      const label = describe({ ...account, alias: name }, account.id, mark, liveSigningIn);
      const expirySummary = account.provider === "claude" && account.status === "ready" && account.token_expires_at
        ? ` · Sign-in ends ${formatExpiryDate(account.token_expires_at)}`
        : "";
      const canDiscard = account.status === "pending" && !account.token;
      const collapsible = account.status === "ready" && !account.cleanup_pending && !mark.needs_signin
        && account.id !== newest && !(account.id in started) && !liveSigningIn;
      const open = !collapsible || expanded.has(account.id) || confirmRevoke === account.id;
      const confirming = !hosted && account.status !== "revoked" && confirmRevoke === account.id;
      return <SettingsCard key={account.id}>
        {collapsible && <SettingsAction
          label={`${label}${expirySummary}`}
          hint={hosted
            ? "Manage sign-in or rename. Revoke from Ghost Kitchen Setup on your personal host."
            : "Manage sign-in, rename, or revoke."}
          actionLabel={open ? `Hide ${name}` : `Manage ${name}`}
          disabled={false}
          onPress={() => toggleExpand(account.id, open)} />}
        {open && <View>
          {(!collapsible || !hosted) && (hosted
            ? <SettingsRow label={`${label}${expirySummary}`}
              hint={account.status === "revoked" ? undefined : canDiscard ? "Discard this unused pending account below." : "Revoke from Ghost Kitchen Setup on your personal host."} />
            : confirming ? <>
              <SettingsRow label={`Revoke ${name}?`}
                error="Running sessions end immediately and uncheckpointed work is lost. Pinned threads stop at their next launch. Agents using all ready accounts move to your remaining ready accounts." />
              <SettingsAction label={`Permanently revoke ${name}`} actionLabel={`Confirm revoke ${name}`} disabled={locked}
                onPress={() => executeRevoke(account)} />
              <SettingsAction label={`Keep ${name} active`} actionLabel="Cancel revoke" disabled={locked}
                onPress={() => setConfirmRevoke(null)} />
            </> : <SettingsAction label={collapsible ? `Revoke ${name} and end its sessions` : `${label}${expirySummary}`}
              actionLabel={account.status !== "revoked" ? `Revoke ${name}`
                : account.cleanup_pending ? `Finish revoking ${account.alias}` : "Revoked"}
              disabled={locked || (account.status === "revoked" && !account.cleanup_pending)}
              onPress={() => account.status === "revoked" ? executeRevoke(account) : setConfirmRevoke(account.id)} />)}
          {browserProviders.includes(account.provider as HostedProvider) && account.status !== "revoked" && (
            <ProviderConnect
              account={account}
              targetRevision={targetRevision}
              locked={locked}
              perform={perform}
              poll={poll}
              active={active}
              changed={refreshAfterChange(account.id)}
              initial={started[account.id]}
              onSigningIn={setRowSigningIn(account.id)}
            />
          )}
          {canDiscard && <SettingsAction
            label={`Remove unused pending account ${name}.`}
            actionLabel={`Discard ${name}`}
            disabled={locked}
            onPress={() => executeDiscard(account)} />}
          {account.status !== "revoked" && <AccountDataTier
            account={account}
            name={name}
            locked={locked}
            save={nextTier => void perform(async () => {
              const result = await setAccountTier({ targetRevision, revision: store.revision, account: account.id, max_data_tier: nextTier });
              if (active.current) {
                setStore(result);
                const resolved = nextTier ?? defaultAccountDataTier(account.provider);
                setNotice({ message: `${name} cleared up to ${dataTierLabels[resolved].toLowerCase()}.`, error: false });
                onAccountsChanged?.();
              }
            }, error => setNotice({ message: message(error, "Could not update the account data tier. Refresh accounts before retrying."), error: true }))} />}
          {account.status !== "revoked" && <RenameAccount
            account={account}
            name={name}
            locked={locked}
            save={nextAlias => void perform(async () => {
              const result = await rename({ targetRevision, revision: store.revision, account: account.id, alias: nextAlias });
              if (active.current) { setStore(result); setNotice({ message: `Renamed to ${nextAlias}.`, error: false }); onAccountsChanged?.(); }
            }, error => setNotice({ message: message(error, "Could not rename the account. Refresh accounts before retrying."), error: true }))} />}
        </View>}
      </SettingsCard>;
    })}
  </SettingsSection>}{children?.(store, update)}</>;
}

/**
 * The ordered account list of one worker. Hidden while routing is off. An
 * empty list keeps the developer's existing profile.
 */
export type LevelUpdate = { targetRevision: string; previousRevision: string; worker: WorkerAccounts };

export function WorkerAccountList({ levelUpdate, targetRevision, agent, name, disabled, onAssigned, snapshot }: { levelUpdate?: LevelUpdate; snapshot?: HostedAccounts; onAssigned?: () => void; targetRevision: string; agent: string; name: string; disabled: boolean }) {
  const list = useRpc(hostedList), show = useRpc(workerShow), assign = useRpc(workerAssign);
  const [store, setStore] = useState<HostedAccounts | null>(null);
  const [saved, setSaved] = useState<WorkerAccounts | null>(null);
  const [draft, setDraft] = useState<AccountRoute[]>([]);
  const [adding, setAdding] = useState(""), [notice, setNotice] = useState<Notice>(null), [generation, setGeneration] = useState(0);
  const { busy, perform, active } = useOnce();
  // A list with pool selectors is edited via persona pinning or CLI; this ordered account editor never rewrites it.
  const adopt = (worker: WorkerAccounts) => { setSaved(worker); setDraft(worker.routes.filter(isAccountRoute)); setGeneration(v => v + 1); };
  const load = () => perform(async () => {
    const accounts = snapshot ?? await list({ targetRevision });
    if (!active.current) return;
    setStore(accounts);
    if (!accounts.enabled) return;
    const worker = await show({ targetRevision, agent });
    if (active.current) { adopt(worker); setNotice(null); }
  }, () => setNotice({ message: "Account order unavailable. Read the saved account list to retry.", error: true }));
  useEffect(() => {
    if (!disabled && (!store || (!store.enabled && snapshot?.enabled))) void load();
  }, [disabled, snapshot?.enabled]);
  // Level and order share a registration revision. Advance the base without adopting over edits.
  useEffect(() => {
    if (!levelUpdate || levelUpdate.targetRevision !== targetRevision || levelUpdate.worker.agent !== agent) return;
    const { previousRevision, worker } = levelUpdate;
    if (saved?.revision === previousRevision && saved.revision !== worker.revision &&
        JSON.stringify(saved.routes) === JSON.stringify(worker.routes)) setSaved(worker);
  }, [levelUpdate, targetRevision, agent, saved]);
  // Keep the draft intact when a subscription is added or revoked.
  const current = snapshot ?? store;
  if (snapshot && !snapshot.enabled) return null;
  if (!current?.enabled) return notice && <>
    <Announce notice={notice} label={`Work accounts for ${name}`} />
    <SettingsAction label="Retry loading this agent’s accounts." actionLabel="Read saved account list" disabled={busy || disabled} onPress={() => void load()} />
  </>;
  if (saved && !saved.routes.every(isAccountRoute)) return <>
    <SettingsRow label={`Work accounts for ${name}`}
      hint="This list selects from your work account pool (for example a pinned provider). Change it under Routing & personas or with `buzz paseo work-accounts assign`." />
    <SettingsAction label="Read this worker's saved account list." actionLabel="Read saved account list" disabled={busy || disabled} onPress={() => void load()} />
    <Announce notice={notice} label={`Work accounts for ${name}`} />
  </>;
  const byId = new Map(current.accounts.map(account => [account.id, account]));
  const locked = busy || disabled || !saved;
  const move = (index: number, to: number) => setDraft(routes => {
    const next = [...routes];
    const [entry] = next.splice(index, 1);
    next.splice(to, 0, entry!);
    return next;
  });
  const available = (account: HostedAccount) => account.status === "ready" && !account.cleanup_pending;
  const compatible = (provider: string) => saved?.compatible_providers?.some(p => p === provider) ?? true;
  const mismatch = draft.some(route => !compatible(route.provider));
  const unavailable = mismatch || draft.some(route => {
    const account = byId.get(route.account);
    return !account || account.provider !== route.provider || !available(account);
  });
  const choices = current.accounts.filter(a => available(a) && compatible(a.provider) && !draft.some(r => r.account === a.id) && hostedProviders.some(([p]) => p === a.provider));
  const changed = JSON.stringify(draft) !== JSON.stringify(saved?.routes ?? []);
  const valid = accountRoutes.safeParse(draft);
  return <>
    <SettingsRow label={`Work accounts for ${name}`}
      hint="A custom order replaces using all ready accounts for this agent. The first entry with quota starts each new thread. A revoked or unverified entry stops the launch; it never moves on to the next entry. Saving an empty list sets this agent to its developer profile; choose Use all ready accounts under Routing & personas to undo it." />
    {saved && <SettingsRow label={saved.routes.length
      ? `Saved order · ${saved.routes.filter(isAccountRoute).map(route => describe(byId.get(route.account), route.account)).join(" → ")}`
      : "No saved order. Check Routing & personas for the active mode. On older managers this uses the developer profile."} />}
    {draft.map((route, index) => <View key={route.account}>
      <SettingsRow label={`${index + 1}. ${describe(byId.get(route.account), route.account)}`} />
      <SettingsInput key={`model-${route.account}-${generation}`} label={`Model for entry ${index + 1}`} initialValue={route.model ?? ""}
        hint="An entry model overrides the routed level. Leave blank to follow that level or, without a policy or level, the agent’s saved model or provider default." disabled={locked}
        onChangeText={(value: string) => setDraft(routes => routes.map(r => r.account === route.account ? { ...r, model: value.trim() || undefined } : r))} />
      <SettingsAction label={`Move entry ${index + 1} up`} actionLabel="Move up" disabled={locked || index === 0} onPress={() => move(index, index - 1)} />
      <SettingsAction label={`Move entry ${index + 1} down`} actionLabel="Move down" disabled={locked || index === draft.length - 1} onPress={() => move(index, index + 1)} />
      <SettingsAction label={`Remove entry ${index + 1} from the list`} actionLabel="Remove" disabled={locked}
        onPress={() => setDraft(routes => routes.filter(r => r.account !== route.account))} />
    </View>)}
    {draft.length < maxRoutes && choices.length > 0 && <SettingsSelect label="Add to this list" value={adding} disabled={locked}
      options={[{ label: "Choose an account", value: "" }, ...choices.map(a => ({ label: describe(a, a.id), value: a.id }))]}
      onValueChange={(id: string) => {
        const account = choices.find(item => item.id === id);
        if (!account || locked) return;
        setDraft(routes => [...routes, { provider: account.provider as HostedProvider, account: account.id }]);
        setAdding("");
      }} />}
    {mismatch ? <SettingsRow label="This agent cannot run one of the providers in its saved order. Remove the incompatible entry before saving."
      hint={saved?.compatible_providers?.length ? `This agent supports ${saved.compatible_providers.map(providerLabel).join(" and ")}.` : "No providers are available for this agent."} />
      : unavailable && <SettingsRow label="An account in this order is unavailable. Restore it or remove the entry before saving." />}
    {!valid.success && <SettingsRow label="Check the account list." error={valid.error.issues[0]?.message} />}
    {saved?.pins.map(pin => <SettingsRow key={`${pin.channel_id}-${pin.thread_root}`}
      label={`Thread ${pin.thread_root.slice(0, 8)} stays on ${describe(byId.get(pin.account), pin.account)}`}
      hint="This thread is pinned to an account other than entry 1. Recovery keeps its pin; only a usage-limit continuation changes it." />)}
    {saved?.pins_truncated && <SettingsRow label="More threads use other accounts than entry 1." />}
    <SettingsAction label={`Save the account list for ${name}. New threads use it; pinned threads keep their account.`} actionLabel="Save account list"
      disabled={locked || unavailable || !changed || !valid.success}
      onPress={() => !locked && !unavailable && changed && saved && valid.success && void perform(async () => {
        const result = await assign({ targetRevision, agent, revision: saved.revision, routes: valid.data });
        onAssigned?.();
        if (!active.current) return;
        adopt(result); setNotice({ message: "Account list saved for new threads.", error: false });
      }, error => setNotice({ message: message(error, "Could not save the account list."), error: true }))} />
    <SettingsAction label="Read this worker's saved account list and discard the draft." actionLabel="Read saved account list" disabled={busy || disabled} onPress={() => void load()} />
    <Announce notice={notice} label={`Work accounts for ${name}`} />
  </>;
}

// For the tests: the provider-generic row model.
export { connectRow, connectReply, pollMs } from "../shared/provider-connect";

/**
 * The hosted daemon's way to order one agent's accounts. Agents come from
 * the roster read, which names each worker and its accounts and nothing
 * else of its settings; the editor is the same as on the personal host.
 */
export function HostedAgentAccounts({ targetRevision, disabled, onAssigned, onMarks, orderVersions, snapshot, levelUpdate, refreshRevision = 0 }: {
  levelUpdate?: LevelUpdate; snapshot?: HostedAccounts; orderVersions?: Record<string, number>; onAssigned?: () => void;
  onMarks?: (marks: Record<string, AccountLiveMark>) => void;
  targetRevision: string; disabled: boolean; refreshRevision?: number;
}) {
  const roster = useRpc(hostedRoster);
  const [workers, setWorkers] = useState<{ agent: string; name: string }[] | null>(null);
  const [agent, setAgent] = useState(""), [notice, setNotice] = useState<Notice>(null);
  const { busy, perform, active } = useOnce();
  const load = () => perform(async () => {
    const result = await roster({ targetRevision });
    if (!active.current) return;
    if (!result.enabled) {
      setNotice({ message: "Routing was turned off. Refresh agents when it returns.", error: true });
      return;
    }
    if (onMarks) {
      const next: Record<string, AccountLiveMark> = {};
      for (const account of result.accounts) {
        if (account.exhausted_until !== undefined || account.needs_signin) {
          next[account.id] = { exhausted_until: account.exhausted_until, needs_signin: account.needs_signin };
        }
      }
      onMarks(next);
    }
    setWorkers(result.workers);
    setNotice(result.workers_truncated ? { message: "Only the first 64 agents are listed.", error: false } : null);
  }, () => setNotice({ message: "Agent status unavailable. Refresh agents to retry.", error: true }));
  const enabled = snapshot?.enabled ?? true;
  const seenRefresh = useRef(refreshRevision);
  useEffect(() => {
    if (!enabled || disabled) return;
    if (!workers || seenRefresh.current !== refreshRevision) {
      seenRefresh.current = refreshRevision;
      void load();
    }
  }, [disabled, enabled, refreshRevision]);
  if (!workers?.length && (!enabled || !notice)) return null;
  const selected = workers?.find(w => w.agent === agent);
  return <SettingsSection title="Agent accounts"><SettingsCard>
    {enabled && !!workers?.length && <SettingsSelect label="Agent" value={selected ? agent : ""} disabled={busy || disabled}
      options={[{ label: "Choose an agent", value: "" }, ...workers.map(w => ({
        label: workers.some(other => other.name === w.name && other.agent !== w.agent) ? `${w.name} (${w.agent.slice(0, 8)})` : w.name,
        value: w.agent,
      }))]}
      onValueChange={setAgent} />}
    {!enabled && selected && <SettingsRow label={`Routing is off. Your draft for ${selected.name} stays here until you change connections or close Setup.`} />}
    {selected && <WorkerAccountList levelUpdate={levelUpdate} snapshot={snapshot} onAssigned={onAssigned} key={`accounts-${agent}-${orderVersions?.[agent] ?? 0}`} targetRevision={targetRevision} agent={agent} name={selected.name} disabled={disabled} />}
    {notice?.error && <SettingsAction label="Read the agent roster again." actionLabel="Refresh agents" disabled={busy || disabled} onPress={() => void load()} />}
    <Announce notice={notice} label="Agent accounts" />
  </SettingsCard></SettingsSection>;
}

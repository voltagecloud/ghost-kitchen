import { useEffect, useRef, useState } from "react";
import { Pressable, Text, View } from "react-native";
import { useRpc, type PluginSurfaceProps } from "@getpaseo/plugin/client";
import { copyText, SettingsAction, SettingsCard, SettingsInput, SettingsRow, SettingsSection, SettingsSelect, TextInput } from "@getpaseo/plugin/client/ui";
import {
  accountAlias, accountRoutes, enableClaude, enableCodex, hostedConnect, hostedList, hostedRoster, hostedProviders, hostedRename, hostedRevoke, hostedSetToken, hostedSignin, hostedSigninCancel, hostedSigninStatus,
  maxRoutes, providerLabel, isAccountRoute, takesToken, tokenFor, tokenPrefixes, tokenRefusals, workerAssign, workerShow,
  type AccountRoute, type ClaudeSignin, type HostedAccount, type HostedAccounts, type HostedProvider, type TokenProvider, type WorkerAccounts,
} from "../shared/hosted-accounts";
import { browserProviders, providerConnect, type ConnectReply } from "../shared/provider-connect";
import { ProviderConnect } from "./provider-connect";

export type Notice = { message: string; error: boolean } | null;
export function Announce({ notice, label }: { notice: Notice; label: string }) {
  if (!notice) return null;
  return <View accessibilityLiveRegion="polite">
    {notice.error ? <SettingsRow label={label} error={notice.message} /> : <SettingsRow label={notice.message} />}
  </View>;
}
const statusLabel: Record<HostedAccount["status"], string> = {
  pending: "sign-in not enrolled", ready: "ready", revoked: "revoked", on_hold: "on hold",
};
const describe = (account: HostedAccount | undefined, id: string) => account
  ? `${providerLabel(account.provider)} · ${account.alias} (${account.cleanup_pending ? "revoked; its sessions or sign-in are not cleaned up yet, finish revoking to retry"
    : account.provider === "codex" && account.status === "pending" ? (account.token ? "Paseo assistant only" : "needs a Paseo token")
    : account.provider === "claude" && account.status === "pending" ? "needs sign-in" : statusLabel[account.status]})`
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

/**
 * Terminal sign-in for one hosted Claude account, kept beside the browser
 * sign-in until the hosted browser handoff is proven. The owner completes
 * Anthropic's own sign-in in a terminal on their hosted Paseo daemon; this
 * card only opens and checks the account's sign-in runner.
 */
function ClaudeSigninControls({ account, targetRevision, locked, perform, active, signedIn }: {
  account: HostedAccount; targetRevision: string; locked: boolean;
  perform: ReturnType<typeof useOnce>["perform"]; active: ReturnType<typeof useOnce>["active"]; signedIn: () => Promise<void>;
}) {
  const start = useRpc(hostedSignin), check = useRpc(hostedSigninStatus), cancel = useRpc(hostedSigninCancel);
  const [signin, setSignin] = useState<ClaudeSignin | null>(null), [token, setToken] = useState("");
  const [notice, setNotice] = useState<Notice>(null);
  const name = account.alias;
  const open = signin && (signin.state === "starting" || signin.state === "waiting");
  // A sign-in this card stopped tracking (Setup reloaded, or the runner's
  // deadline passed) must stay reachable: an account that is not ready
  // always offers Check and Cancel.
  const reachable = !!open || account.status !== "ready";
  return <View>
    <SettingsAction label={account.status === "ready" ? `Reconnect ${name}. Its current sign-in stays until the new one is checked.` : `Sign in ${name} with its Claude subscription.`}
      actionLabel={account.status === "ready" ? `Reconnect ${name}` : `Sign in ${name}`} disabled={locked || !!open}
      onPress={() => void perform(async () => {
        const result = await start({ targetRevision, account: account.id });
        if (!active.current) return;
        setSignin(result); setToken(result.token ?? "");
        setNotice({ message: `The sign-in runner for ${name} is starting. Select Check sign-in in a few seconds.`, error: false });
      }, error => {
        // An earlier sign-in is still open: track it so it can be checked or cancelled.
        if (message(error, "").includes("already open")) {
          setSignin({ account: account.id, state: "starting" });
          setNotice({ message: `A sign-in for ${name} is already open. Check it, or cancel it and sign in again for a new connect token.`, error: false });
        } else setNotice({ message: message(error, "Could not open the sign-in."), error: true });
      })} />
    {reachable && <SettingsAction label={`Check the sign-in for ${name}.`} actionLabel={`Check sign-in for ${name}`} disabled={locked}
      onPress={() => void perform(async () => {
        const result = await check({ targetRevision, account: account.id });
        if (!active.current) return;
        setSignin(result);
        if (result.state === "ready") { setToken(""); setNotice({ message: `${name} is signed in${result.subscription_type ? ` (${result.subscription_type})` : ""}.`, error: false }); await signedIn(); }
        else if (result.state === "needs_signin") { setToken(""); setNotice({ message: `${name} is not signed in with a Claude subscription. Sign in again.`, error: true }); await signedIn(); }
        else setNotice(null);
      }, error => setNotice({ message: message(error, "Could not check the sign-in."), error: true }))} />}
    {signin?.state === "waiting" && signin.address && <SettingsRow
      label={`In a terminal on your hosted Paseo host, run: buzz-claude-signin connect ${signin.address}`}
      hint={`Enter the connect token when asked, then finish Claude's own sign-in in that terminal. The token is: ${token}. It opens only this sign-in, once.`} />}
    {reachable && <SettingsAction label={`Close the sign-in for ${name} without changing the account.`} actionLabel={`Cancel sign-in for ${name}`} disabled={locked}
      onPress={() => void perform(async () => {
        await cancel({ targetRevision, account: account.id });
        if (!active.current) return;
        setSignin(null); setToken(""); setNotice({ message: `The sign-in for ${name} is closed.`, error: false });
      }, error => setNotice({ message: message(error, "Could not close the sign-in."), error: true }))} />}
    <Announce notice={notice} label={`Sign-in for ${name}`} />
  </View>;
}

type Theme = PluginSurfaceProps["theme"];
const tokenHelp: Record<TokenProvider, string> = {
  claude: "Claude subscription token from claude setup-token",
  codex: "ChatGPT workspace access token",
};
const tokenBrand: Record<TokenProvider, string> = { claude: "Claude", codex: "ChatGPT" };
const tokenIssuer: Record<TokenProvider, string> = { claude: "claude.ai", codex: "your ChatGPT workspace" };
type TokenRequest = { revision: string; token: string | null };

/**
 * Paseo use of one hosted Claude or Codex account. The owner pastes a
 * subscription token once; the hosted Paseo assistant then offers the
 * account in its provider picker. The field is cleared before the request,
 * and no reply carries the token. A request that the manager stored but
 * could not deliver to the daemon is kept, outside React state, only for
 * its Retry: until a retry succeeds, another token request replaces it, or
 * the card unmounts.
 */
function PaseoToken({ account, name, provider, hosted, revision, targetRevision, locked, perform, active, adopt, changed, onEnabled, theme }: {
  account: HostedAccount; name: string; provider: TokenProvider; hosted: boolean; revision: string; targetRevision: string; locked: boolean;
  perform: ReturnType<typeof useOnce>["perform"]; active: ReturnType<typeof useOnce>["active"];
  adopt: (store: HostedAccounts) => void; changed: () => Promise<void>; onEnabled?: () => void; theme?: Theme;
}) {
  const setToken = useRpc(hostedSetToken), enable = useRpc(enableCodex), enableClaudeWorker = useRpc(enableClaude);
  const [draft, setDraft] = useState(""), [notice, setNotice] = useState<Notice>(null);
  const pending = useRef<TokenRequest | null>(null);
  const [retry, setRetry] = useState<"save" | "remove" | null>(null);
  const brand = tokenBrand[provider], label = `${tokenHelp[provider]} for ${name}`;
  const on = account.token === true;
  const parsed = draft.trim() === "" ? null : tokenFor(provider).safeParse(draft);
  const send = (request: TokenRequest) => void perform(async () => {
    setNotice(null);
    // A new request replaces an undelivered one; a retry keeps it until it succeeds.
    if (request !== pending.current) { pending.current = null; setRetry(null); }
    const result = await setToken({ targetRevision, account: account.id, ...request });
    if (!active.current) return;
    pending.current = null; setRetry(null);
    adopt(result);
    if (request.token && result.accounts.some(a => a.id === account.id && a.status === "on_hold")) return;
    setNotice({ message: request.token
      ? `Allow about a minute for ${name} to appear in the assistant picker.`
      : `${name} is off in Paseo. Its Paseo conversations stop within about two minutes. The token stays valid until you revoke it at ${tokenIssuer[provider]}.`, error: false });
  }, error => {
    const text = message(error, "Could not update Paseo for this account.");
    if (text.includes(tokenRefusals.delivery)) {
      // Stored, not delivered: the same request with the same revision repeats the daemon write.
      pending.current = request; setRetry(request.token ? "save" : "remove");
      setNotice({ message: request.token
        ? `${name}'s token is saved, but your hosted Paseo daemon was not updated, so the account is not in Paseo yet. Select Retry.`
        : `${name}'s token is removed, but your hosted Paseo daemon was not updated and can still use it. Select Retry.`, error: true });
      void changed().catch(() => undefined);
    } else setNotice({ message: request.token && request !== pending.current ? `${text} The token was not kept; paste it again to retry.` : text, error: true });
  });
  const save = () => {
    if (locked || !parsed?.success) return;
    const token = parsed.data;
    // Clear the field before the request: the draft is never kept after it.
    setDraft("");
    send({ revision, token });
  };
  const textStyle = { color: theme?.colors.foreground };
  const borderColor = theme?.colors.border ?? "rgba(128, 128, 128, 0.5)";
  const unavailable = locked || !parsed?.success;
  const action = on ? `Replace token for ${name}` : `Use ${name} in Paseo`;
  return <View>
    {on && !retry && <SettingsRow label={`Paseo for ${name}: on`}
      hint={account.status === "on_hold" ? "Paused while this account is on hold."
        : `Start a new conversation and choose Personal assistant (${brand} · ${account.alias}).`} />}
    <View style={{ paddingHorizontal: 16, paddingBottom: 16, gap: 8 }}>
      <Text aria-hidden style={textStyle}>{tokenHelp[provider]}</Text>
      <View style={{ flexDirection: "row", alignItems: "center", flexWrap: "wrap", gap: 12 }}>
        <TextInput accessibilityLabel={label} value={draft} secureTextEntry editable={!locked}
          placeholder={`${tokenPrefixes[provider]}…`} placeholderTextColor={theme?.colors.foregroundMuted} autoCapitalize="none" autoCorrect={false}
          style={[textStyle, { flexGrow: 1, flexShrink: 1, flexBasis: 240, minWidth: 0, maxWidth: "100%", minHeight: 44,
            borderWidth: 1, borderRadius: 8, borderColor, backgroundColor: theme?.colors.surface2, paddingHorizontal: 12, paddingVertical: 8 }]}
          onChangeText={setDraft} onSubmitEditing={save} />
        <Pressable accessibilityRole="button" accessibilityLabel={action} accessibilityState={{ disabled: unavailable }}
          disabled={unavailable} onPress={save}
          style={({ pressed }) => ({
            maxWidth: "100%",
            minHeight: 44,
            minWidth: 44,
            justifyContent: "center",
            alignItems: "center",
            borderWidth: 1,
            borderColor: unavailable ? borderColor : (theme?.colors.accent ?? borderColor),
            backgroundColor: unavailable ? "transparent" : theme?.colors.accent,
            borderRadius: 10,
            paddingHorizontal: 16,
            paddingVertical: 8,
            opacity: unavailable ? 0.5 : pressed ? 0.72 : 1,
          })}>
          <Text
            accessible={false}
            style={{ color: unavailable ? theme?.colors.foreground : (theme?.colors.accentForeground ?? theme?.colors.foreground), fontWeight: "600" }}
            numberOfLines={1}
            ellipsizeMode="middle"
          >
            {action}
          </Text>
        </Pressable>
      </View>
      {parsed && !parsed.success && <Text accessibilityRole="alert" style={{ color: theme?.colors.statusDanger }}>{parsed.error.issues[0]?.message}</Text>}
    </View>
    {on && <SettingsAction label={`Remove ${name}'s token and stop its Paseo conversations. Worker settings stay the same.`}
      actionLabel={`Remove ${name} from Paseo`} disabled={locked} onPress={() => send({ revision, token: null })} />}
    {retry && <SettingsAction label={`Send the same ${retry === "save" ? "token" : "removal"} for ${name} again to update your hosted Paseo daemon.`}
      actionLabel={`Retry Paseo update for ${name}`} disabled={locked}
      onPress={() => pending.current && send(pending.current)} />}
    {account.provider === "codex" && account.status === "pending" && on && !draft && !retry && (hosted
      ? <SettingsRow label={`Enable ${name} for workers from Ghost Kitchen Setup on your personal host.`} />
      : <SettingsAction label="Authorize the saved token for your Codex workers. Workers using all ready accounts can bill this subscription on new threads."
        actionLabel={`Use ${name} for workers`} disabled={locked}
        onPress={() => !locked && void perform(async () => {
          const result = await enable({ targetRevision, revision, account: account.id });
          if (!active.current) return;
          adopt(result);
          const enabled = result.accounts.some(a => a.id === account.id && a.provider === "codex" && a.status === "ready");
          if (enabled) onEnabled?.();
          setNotice(enabled
            ? { message: `${name} is ready for Codex workers. Check Automatic routing for new threads.`, error: false }
            : { message: "Worker enrollment was not confirmed. Refresh accounts.", error: true });
        }, error => setNotice({ message: message(error, "Refresh accounts before retrying worker enrollment."), error: true }))} />)}
    {account.provider === "codex" && account.status === "ready" &&
      <SettingsRow label={`Workers keep the token you enabled for ${name}, even if you change or remove its Paseo token. Revoke the account to stop worker use.`} />}
    {account.provider === "claude" && (account.status === "pending" || (account.status === "ready" && !account.worker_token)) && on && !draft && !retry && (hosted
      ? <SettingsRow label={`Enable ${name} for workers from Ghost Kitchen Setup on your personal host.`} />
      : <SettingsAction
        label={account.status === "ready"
          ? "Authorize the saved subscription token so multiple Claude workers can run concurrently without the single-pod volume lock."
          : "Authorize the saved subscription token for concurrent Claude workers. Workers using all ready accounts can bill this subscription on new threads."}
        actionLabel={`Use ${name} for workers`} disabled={locked}
        onPress={() => !locked && void perform(async () => {
          const result = await enableClaudeWorker({ targetRevision, revision, account: account.id });
          if (!active.current) return;
          adopt(result);
          const enabled = result.accounts.some(a => a.id === account.id && a.provider === "claude" && a.status === "ready" && a.worker_token === true);
          if (enabled) onEnabled?.();
          setNotice(enabled
            ? { message: `${name} is ready for concurrent Claude workers. Check Automatic routing for new threads.`, error: false }
            : { message: "Worker enrollment was not confirmed. Refresh accounts.", error: true });
        }, error => setNotice({ message: message(error, "Refresh accounts before retrying worker enrollment."), error: true }))} />)}
    {account.provider === "claude" && account.status === "ready" && account.worker_token &&
      <SettingsRow label={`Workers keep the token you enabled for ${name} and run concurrently without a volume lock, even if you change or remove its Paseo token. Revoke the account to stop worker use.`} />}
    <Announce notice={notice} label={`Paseo for ${name}`} />
  </View>;
}

// Older versions allowed several pending Codex rows with the same name.
// The picker uses the alias, while every edit must target the immutable ID.
function namesakes(accounts: HostedAccount[], name: string) {
  return accounts.filter(a => a.status !== "revoked" && a.alias.toLowerCase() === name.toLowerCase());
}
const codexNameTaken = (accounts: HostedAccount[], name: string) => namesakes(accounts, name).some(a => a.provider === "codex");

function RenameDuplicate({ name, accounts, locked, save }: {
  name: string; accounts: HostedAccount[]; locked: boolean; save: (alias: string) => void;
}) {
  const [value, setValue] = useState("");
  const valid = accountAlias.safeParse(value);
  const taken = codexNameTaken(accounts, value);
  return <>
    <SettingsInput label={`New name for ${name}`} initialValue="" disabled={locked} onChangeText={setValue}
      hint="These Codex accounts share a name. Give each a different name so you can tell them apart in the Paseo picker." />
    {!!value && (!valid.success || taken) && <SettingsRow label="Check the new name."
      error={taken ? "That Codex name is already in use." : valid.error?.issues[0]?.message} />}
    <SettingsAction label={`Change the display name of ${name}.`} actionLabel={`Rename ${name}`}
      disabled={locked || !valid.success || taken} onPress={() => !locked && valid.success && !taken && save(valid.data)} />
  </>;
}

/**
 * Ghost Kitchen Setup → Accounts: the owner's hosted accounts. Hidden while the
 * Sandbox manager has routing off or does not support it.
 */
export function HostedWorkAccounts({ targetRevision, disabled, hosted = false, theme, onSnapshot, onAccountsChanged, children }: {
  targetRevision: string; disabled: boolean; hosted?: boolean; theme?: Theme;
  onSnapshot?: (value: { targetRevision: string; store: HostedAccounts }) => void;
  onAccountsChanged?: () => void;
  children?: (store: HostedAccounts, update: (next: HostedAccounts) => void) => React.ReactNode;
}) {
  const list = useRpc(hostedList), connect = useRpc(hostedConnect), rename = useRpc(hostedRename), revoke = useRpc(hostedRevoke), signin = useRpc(providerConnect);
  const [store, setStore] = useState<HostedAccounts | null>(null);
  const [provider, setProvider] = useState<HostedProvider>("claude");
  const [alias, setAlias] = useState(""), [generation, setGeneration] = useState(0);
  const [notice, setNotice] = useState<Notice>(null);
  // Accounts shown with the terminal sign-in, expanded ready cards, pending revoke confirmation, and first reply of a sign-in started on add.
  const [terminal, setTerminal] = useState<ReadonlySet<string>>(new Set());
  const [expanded, setExpanded] = useState<ReadonlySet<string>>(new Set());
  const [confirmRevoke, setConfirmRevoke] = useState<string | null>(null);
  const [newest, setNewest] = useState<string>();
  const [started, setStarted] = useState<Record<string, ConnectReply>>({});
  const { busy, perform, poll, active } = useOnce();
  useEffect(() => { setConfirmRevoke(null); }, [targetRevision]);
  const load = () => perform(async () => {
    setConfirmRevoke(null);
    const result = await list({ targetRevision });
    if (active.current) { setStore(result); setNotice(null); }
  }, error => setNotice({ message: message(error, "Could not read accounts. Refresh accounts to retry."), error: true }));
  useEffect(() => {
    if (store) onSnapshot?.({ targetRevision, store });
  }, [store, targetRevision, onSnapshot]);
  // Inside a running request: read the accounts again without a second lock.
  const refresh = async () => {
    const result = await list({ targetRevision });
    if (active.current) setStore(result);
  };
  const keepOpen = (id: string) => setExpanded(current => current.has(id) ? current : new Set([...current, id]));
  const refreshAfterChange = (id: string) => async () => {
    keepOpen(id);
    await refresh();
    if (active.current) onAccountsChanged?.();
  };
  useEffect(() => { if (!store && !disabled) void load(); }, [disabled]);
  if (!store) return notice && <SettingsSection title="Accounts"><SettingsCard>
    <Announce notice={notice} label="Accounts" />
    <SettingsAction label="Try loading your accounts again." actionLabel="Refresh accounts" disabled={busy || disabled} onPress={() => void load()} />
  </SettingsCard></SettingsSection>;
  // On a personal host the manager accepts one request at a time. Start
  // the routing read only after the account list has finished loading.
  // A routing refresh must not replace a newer account edit or sign-in.
  const update = (next: HostedAccounts) => setStore(current => current === store ? next : current);
  const parsed = alias === "" ? null : accountAlias.safeParse(alias);
  const locked = busy || disabled;
  const toggle = (id: string) => setTerminal(current => {
    const next = new Set(current);
    if (!next.delete(id)) next.add(id);
    return next;
  });
  const toggleExpand = (id: string, currentlyOpen: boolean) => {
    setExpanded(current => {
      const next = new Set(current);
      if (currentlyOpen) next.delete(id);
      else next.add(id);
      return next;
    });
    if (confirmRevoke === id) setConfirmRevoke(null);
  };
  // Keep the next step beside Add account, even with a long account list.
  const first = store.accounts.find(a => a.id === newest);
  const rows = first ? [first, ...store.accounts.filter(a => a !== first)] : store.accounts;
  const duplicate = provider === "codex" && codexNameTaken(store.accounts, alias || "Codex");
  const ready = store.accounts.filter(account => account.status === "ready" && !account.cleanup_pending);
  const executeRevoke = (account: HostedAccount) => void perform(async () => {
    setConfirmRevoke(null);
    const result = await revoke({ targetRevision, revision: store.revision, account: account.id });
    if (!active.current) return;
    setStore(result);
    onAccountsChanged?.();
    setNotice({ message: `${account.alias} is revoked. Its running sessions ended, and their uncheckpointed work is lost. Threads pinned to it stop at their next launch. Agents that use all ready accounts move to your other ready accounts of its provider. When none is left, their new threads stop until you connect an account or choose Developer profile for them.`, error: false });
  }, error => {
    setNotice({ message: message(error, "Could not revoke the account."), error: true });
    // The revoke may have been stored before its cleanup failed: read
    // the accounts again so a retry, if needed, is offered.
    void refresh().catch(() => undefined);
  });
  return <>{store.enabled && <SettingsSection title="Accounts"><SettingsCard>
    <SettingsRow label={ready.length ? `Ready for workers · ${ready.map(account => account.alias).join(", ")}` : "No subscriptions ready for workers"}
      hint="Check Automatic routing for each agent’s next thread. Hosted Gemini requires a Voltage Google account." />
    <SettingsSelect<HostedProvider> label="Provider" value={provider} disabled={locked}
      options={hostedProviders.map(([value, label]) => ({ value, label }))} onValueChange={setProvider} />
    <SettingsInput key={`alias-${generation}`} label="Account name" initialValue="" disabled={locked}
      hint={duplicate ? undefined : provider === "claude" ? "Optional. Without one, the account takes the email it signs in with." : "Optional. A display name only, such as Voltage A."}
      error={parsed && !parsed.success ? parsed.error.issues[0]?.message : duplicate && alias ? "That Codex account name is already in use." : undefined}
      onChangeText={setAlias} />
    <SettingsAction label={browserProviders.includes(provider) ? `Add a ${providerLabel(provider)} account and open its sign-in.`
      : duplicate ? "Enter a different name to add another Codex subscription."
      : provider === "codex" ? "You can enable worker access separately."
      : "Add a Gemini account, then enroll it from your terminal."} actionLabel="Add account"
      disabled={locked || duplicate || (parsed !== null && !parsed.success)}
      onPress={() => !locked && !duplicate && (!parsed || parsed.success) && void perform(async () => {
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
        // The row mounts with its first reply, so it starts polling at once.
        if (added && reply) setStarted(current => ({ ...current, [added.id]: reply }));
        setNewest(added?.id);
        setStore(result); setAlias(""); setGeneration(v => v + 1);
        setNotice(null);
        if (failure) setNotice({ message: `${added?.alias} was added. ${message(failure, "Its sign-in did not start.")} Select Sign in to retry.`, error: true });
        else if (!reply && provider !== "codex") setNotice({ message: `${added?.alias ?? "The account"} was added. Enroll its sign-in before an agent can use it.`, error: false });
      }, error => setNotice({ message: message(error, "Could not add the account."), error: true }))} />
    {!rows.length && <SettingsRow label="No accounts yet." />}
    <SettingsAction label="Read the accounts again." actionLabel="Refresh accounts" disabled={locked} onPress={() => void load()} />
    <Announce notice={notice} label="Accounts" />
  </SettingsCard>
    {rows.map(account => {
      const matches = namesakes(store.accounts, account.alias).filter(a => a.id !== account.id);
      const repeated = account.provider === "codex" && account.status !== "revoked" && matches.some(a => a.provider === "codex");
      const name = matches.length && account.status !== "revoked" ? `${account.alias} · ${account.id.slice(3, 11)}` : account.alias;
      const label = account.provider === "codex" && account.status === "pending" && !account.token && !account.cleanup_pending
        ? name === "Codex" ? name : `Codex · ${name}`
        : describe({ ...account, alias: name }, account.id);
      const collapsible = account.status === "ready" && !account.cleanup_pending && !repeated
        && account.id !== newest && !(account.id in started) && !terminal.has(account.id);
      const open = !collapsible || expanded.has(account.id) || confirmRevoke === account.id;
      const confirming = !hosted && account.status !== "revoked" && confirmRevoke === account.id;
      return <SettingsCard key={account.id}>
        {collapsible && <SettingsAction
          label={`${label}${account.token === true ? " · Paseo on" : ""}`}
          hint={hosted
            ? "Manage sign-in and Paseo assistant access. Revoke from Ghost Kitchen Setup on your personal host."
            : "Manage sign-in, Paseo assistant access, or revoke."}
          actionLabel={open ? `Hide ${name}` : `Manage ${name}`}
          disabled={false}
          onPress={() => toggleExpand(account.id, open)} />}
        {open && <View>
          {(!collapsible || !hosted) && (hosted
            // Revoking stays with the owner key.
            ? <SettingsRow label={label} hint={account.status === "revoked" ? undefined : "Revoke from Ghost Kitchen Setup on your personal host."} />
            : confirming ? <>
              <SettingsRow label={`Revoke ${name}?`}
                error="Running sessions end immediately and uncheckpointed work is lost. Pinned threads stop at their next launch. Agents using all ready accounts move to your remaining ready accounts." />
              <SettingsAction label={`Permanently revoke ${name}`} actionLabel={`Confirm revoke ${name}`} disabled={locked}
                onPress={() => executeRevoke(account)} />
              <SettingsAction label={`Keep ${name} active`} actionLabel="Cancel revoke" disabled={locked}
                onPress={() => setConfirmRevoke(null)} />
            </> : <SettingsAction label={collapsible ? `Revoke ${name} and end its sessions` : label}
              actionLabel={account.status !== "revoked" ? `Revoke ${name}`
                : account.cleanup_pending ? `Finish revoking ${account.alias}` : "Revoked"}
              disabled={locked || (account.status === "revoked" && !account.cleanup_pending)}
              onPress={() => account.status === "revoked" ? executeRevoke(account) : setConfirmRevoke(account.id)} />)}
          {account.provider === "claude" && account.status !== "revoked" && (terminal.has(account.id)
            ? <ClaudeSigninControls account={account} targetRevision={targetRevision} locked={locked} perform={perform} active={active} signedIn={refreshAfterChange(account.id)} />
            : <ProviderConnect account={account} targetRevision={targetRevision} locked={locked} perform={perform} poll={poll}
                active={active} changed={refreshAfterChange(account.id)} initial={started[account.id]} />)}
          {account.provider === "claude" && account.status !== "revoked" && <SettingsAction
            label={terminal.has(account.id) ? `Sign in ${account.alias} in the browser instead.` : `Sign in ${account.alias} from a terminal on your hosted Paseo host instead.`}
            actionLabel={terminal.has(account.id) ? "Use the browser instead" : "Use a terminal instead"} disabled={locked}
            onPress={() => toggle(account.id)} />}
          {repeated && <RenameDuplicate name={name} accounts={store.accounts} locked={locked}
            save={alias => void perform(async () => {
              const result = await rename({ targetRevision, revision: store.revision, account: account.id, alias });
              if (active.current) { setStore(result); setNotice(null); onAccountsChanged?.(); }
            }, error => setNotice({ message: message(error, "Could not rename the account. Refresh accounts before retrying."), error: true }))} />}
          {takesToken(account.provider) && account.status !== "revoked" &&
            <PaseoToken hosted={hosted} account={account} name={name} provider={account.provider} revision={store.revision} targetRevision={targetRevision} locked={locked}
              perform={perform} active={active} adopt={setStore} changed={refresh} onEnabled={() => { keepOpen(account.id); onAccountsChanged?.(); }} theme={theme} />}
          {account.provider === "gemini" && account.status === "pending" &&
            <SettingsAction
              label="Enroll Gemini from your terminal with buzz paseo work-accounts enroll-gemini."
              hint="Run this on your enrolled personal host, then choose Refresh accounts."
              actionLabel="Copy enroll command"
              disabled={locked}
              onPress={() => void perform(async () => {
                await copyText("buzz paseo work-accounts enroll-gemini");
                if (active.current) setNotice({ message: "Gemini enroll command copied. Run it in your terminal, then refresh accounts.", error: false });
              }, () => setNotice({ message: "Cannot copy to the clipboard.", error: true }))} />}
        </View>}
      </SettingsCard>;
    })}
  </SettingsSection>}{children?.(store, update)}</>;
}

/**
 * The ordered account list of one worker. Hidden while routing is off. An
 * empty list keeps the developer's existing profile.
 */
export function WorkerAccountList({ targetRevision, agent, name, disabled, onAssigned, snapshot }: { snapshot?: HostedAccounts; onAssigned?: () => void; targetRevision: string; agent: string; name: string; disabled: boolean }) {
  const list = useRpc(hostedList), show = useRpc(workerShow), assign = useRpc(workerAssign);
  const [store, setStore] = useState<HostedAccounts | null>(null);
  const [saved, setSaved] = useState<WorkerAccounts | null>(null);
  const [draft, setDraft] = useState<AccountRoute[]>([]);
  const [adding, setAdding] = useState(""), [notice, setNotice] = useState<Notice>(null), [generation, setGeneration] = useState(0);
  const { busy, perform, active } = useOnce();
  // A list with pool selectors is edited with `buzz paseo work-accounts`; this editor never rewrites it.
  const adopt = (worker: WorkerAccounts) => { setSaved(worker); setDraft(worker.routes.filter(isAccountRoute)); setGeneration(v => v + 1); };
  const load = () => perform(async () => {
    const accounts = snapshot ?? await list({ targetRevision });
    if (!active.current) return;
    setStore(accounts);
    if (!accounts.enabled) return;
    const worker = await show({ targetRevision, agent });
    if (active.current) { adopt(worker); setNotice(null); }
  }, error => setNotice({ message: message(error, "Could not read this worker's accounts."), error: true }));
  useEffect(() => {
    if (!disabled && (!store || (!store.enabled && snapshot?.enabled))) void load();
  }, [disabled, snapshot?.enabled]);
  // Keep the draft intact when a subscription is added or revoked.
  const current = snapshot ?? store;
  if (snapshot && !snapshot.enabled) return null;
  if (!current?.enabled) return notice && <>
    <Announce notice={notice} label={`Work accounts for ${name}`} />
    <SettingsAction label="Retry loading this agent’s accounts." actionLabel="Read saved account list" disabled={busy || disabled} onPress={() => void load()} />
  </>;
  if (saved && !saved.routes.every(isAccountRoute)) return <>
    <SettingsRow label={`Work accounts for ${name}`}
      hint="This list selects from your work account pool. Edit it with `buzz paseo work-accounts assign`; this editor cannot change it." />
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
      hint="A custom order replaces using all ready accounts for this agent. The first entry with quota starts each new thread. A revoked or unverified entry stops the launch; it never moves on to the next entry. Saving an empty list sets this agent to its developer profile; choose Use all ready accounts under Automatic routing to undo it." />
    {saved && <SettingsRow label={saved.routes.length
      ? `Saved order · ${saved.routes.filter(isAccountRoute).map(route => describe(byId.get(route.account), route.account)).join(" → ")}`
      : "No saved order. Check Automatic routing for the active mode. On older managers this uses the developer profile."} />}
    {draft.map((route, index) => <View key={route.account}>
      <SettingsRow label={`${index + 1}. ${describe(byId.get(route.account), route.account)}`} />
      <SettingsInput key={`model-${route.account}-${generation}`} label={`Model for entry ${index + 1}`} initialValue={route.model ?? ""}
        hint={route.provider === "codex" ? "Leave blank to keep the agent’s saved model or use the provider default if none is set." : "Leave blank for the provider's default."} disabled={locked}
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
        // The session's routing preview outlives this agent's editor.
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
export function HostedAgentAccounts({ targetRevision, disabled, onAssigned, orderVersions, snapshot }: { snapshot?: HostedAccounts; orderVersions?: Record<string, number>; onAssigned?: () => void; targetRevision: string; disabled: boolean }) {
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
    setWorkers(result.workers);
    setNotice(result.workers_truncated ? { message: "Only the first 64 agents are listed.", error: false } : null);
  }, error => setNotice({ message: message(error, "Could not read your agents."), error: true }));
  // Keep the selected editor mounted while the manager temporarily disables
  // routing. Its draft belongs to the connection, not to a list refresh.
  const enabled = snapshot?.enabled ?? true;
  useEffect(() => { if (enabled && !workers && !disabled) void load(); }, [disabled, enabled]);
  if (!workers?.length && (!enabled || !notice)) return null;
  const selected = workers?.find(w => w.agent === agent);
  return <SettingsSection title="Agent accounts"><SettingsCard>
    {enabled && !!workers?.length && <SettingsSelect label="Agent" value={selected ? agent : ""} disabled={busy || disabled}
      options={[{ label: "Choose an agent", value: "" }, ...workers.map(w => ({ label: w.name, value: w.agent }))]}
      onValueChange={setAgent} />}
    {!enabled && selected && <SettingsRow label={`Routing is off. Your draft for ${selected.name} stays here until you change connections or close Setup.`} />}
    {selected && <WorkerAccountList snapshot={snapshot} onAssigned={onAssigned} key={`accounts-${agent}-${orderVersions?.[agent] ?? 0}`} targetRevision={targetRevision} agent={agent} name={selected.name} disabled={disabled} />}
    {notice?.error && <SettingsAction label="Read the agent roster again." actionLabel="Refresh agents" disabled={busy || disabled} onPress={() => void load()} />}
    <Announce notice={notice} label="Agent accounts" />
  </SettingsCard></SettingsSection>;
}

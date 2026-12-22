import { useEffect, useRef, useState } from "react";
import { View } from "react-native";
import { useRpc } from "@getpaseo/plugin/client";
import { copyText, SettingsAction, SettingsCard, SettingsInput, SettingsRow, SettingsSection, SettingsSelect } from "@getpaseo/plugin/client/ui";
import { newAccountName, accountProvider, addWorkAccount, prepareWorkAccount, workAccounts } from "../shared/work-accounts";

export function WorkAccounts() {
  const list = useRpc(workAccounts);
  const prepare = useRpc(prepareWorkAccount);
  const add = useRpc(addWorkAccount);
  const [accounts, setAccounts] = useState<Awaited<ReturnType<typeof list>>>();
  const [provider, setProvider] = useState<"codex" | "claude">("codex");
  const [name, setName] = useState("");
  const [command, setCommand] = useState<string>();
  const [notice, setNotice] = useState<{ text: string; failed?: boolean }>();
  const [busy, setBusy] = useState(false);
  const active = useRef(true);
  const pending = useRef(false);
  useEffect(() => {
    active.current = true;
    void load();
    return () => { active.current = false; };
  }, []);

  async function perform(action: () => Promise<void>, error: string) {
    if (pending.current) return;
    pending.current = true;
    setBusy(true);
    setNotice(undefined);
    try { await action(); }
    catch { if (active.current) setNotice({ text: error, failed: true }); }
    finally { pending.current = false; if (active.current) setBusy(false); }
  }

  function load() {
    return perform(async () => {
      const result = await list({});
      if (active.current) setAccounts(result);
    }, "Could not load the work accounts for this host.");
  }

  const parsedName = newAccountName.safeParse(name);
  const input = parsedName.success ? { provider, name: parsedName.data } : undefined;
  const nameError = name.trim() && !parsedName.success
    ? (parsedName.error.issues[0]?.message ?? "Use lowercase letters, digits or hyphens.")
    : null;
  if (accounts?.local === false) return <SettingsSection title="Work accounts">
    <SettingsCard>
      <SettingsRow label="This is a hosted daemon." hint="Named subscriptions are managed on your personal host. For hosted agents, open Ghost Kitchen Setup and use its Accounts section." />
    </SettingsCard>
  </SettingsSection>;
  return <SettingsSection title="Work accounts">
    <SettingsCard>
      {accounts?.local && <SettingsRow label="Local workstation accounts" hint="Choose a named subscription in the provider picker when you start a new agent on this machine. Hosted daemon accounts live in Ghost Kitchen Setup." />}
      {accounts?.local && (accounts.routes.length
        ? accounts.routes.map(route => <SettingsRow key={route.id} label={route.label} hint={route.org ? `Organization ${route.org}` : undefined} />)
        : <SettingsRow label="No named work accounts on this host yet." hint="Add a Codex or Claude Code subscription below to separate work and personal usage." />)}
    </SettingsCard>
    {accounts?.local && <SettingsCard>
      <SettingsSelect label="Provider" value={provider} disabled={busy}
        options={[{ label: "Codex", value: "codex" }, { label: "Claude Code", value: "claude" }]}
        onValueChange={value => { setProvider(accountProvider.parse(value)); setCommand(undefined); setNotice(undefined); }} />
      <SettingsInput label="Account name" initialValue="" hint="Use lowercase letters, digits or hyphens, such as code-review." error={nameError} disabled={busy}
        onChangeText={value => { setName(value); setCommand(undefined); setNotice(undefined); }} />
      <SettingsAction label="Open the provider’s sign-in in a terminal on this host." actionLabel="Prepare sign-in" disabled={busy || !input}
        onPress={() => input && void perform(async () => {
          const result = await prepare(input);
          if (active.current) setCommand(result.command);
        }, "Could not prepare sign-in. Install the provider CLI on this host and choose a different account name.")} />
      {command && input && <>
        <SettingsAction label="Run the sign-in command in a terminal and sign in with any work or personal subscription." actionLabel="Copy sign-in command" disabled={busy}
          onPress={() => void perform(async () => {
            await copyText(command);
            if (active.current) setNotice({ text: "Sign-in command copied." });
          }, "Could not copy the sign-in command.")} />
        <SettingsAction label="After sign-in, verify the account and add it to Paseo." actionLabel="Check and add" disabled={busy}
          onPress={() => void perform(async () => {
            const route = await add(input);
            if (!active.current) return;
            setAccounts(previous => previous && ({ ...previous, routes: [...previous.routes.filter(item => item.id !== route.id), route].sort((a, b) => a.id.localeCompare(b.id)) }));
            setCommand(undefined);
            setNotice({ text: `${route.label} is available for new sessions.` });
          }, "Could not add this route. Finish the subscription sign-in or choose a different account name.")} />
      </>}
    </SettingsCard>}
    <View accessibilityLiveRegion="polite">
      {busy && <SettingsRow label="Checking account settings…" />}
      {notice && <SettingsRow label={notice.failed ? "Work accounts" : notice.text} error={notice.failed ? notice.text : undefined} />}
      {notice?.failed && !accounts && <SettingsRow label="Account status is unknown, not empty." hint="Existing accounts are unchanged. Retry; if it keeps failing, check that this host's Paseo is running." />}
      {notice?.failed && !accounts && <SettingsAction label="Load the work accounts again." actionLabel="Retry" disabled={busy}
        onPress={() => void load()} />}
    </View>
  </SettingsSection>;
}

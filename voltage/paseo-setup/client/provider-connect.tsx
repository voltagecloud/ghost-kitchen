import { useEffect, useRef, useState } from "react";
import { View } from "react-native";
import { openExternalUrl, useRpc } from "@getpaseo/plugin/client";
import { copyText, SettingsAction, SettingsInput, SettingsRow } from "@getpaseo/plugin/client/ui";
import { providerLabel, type HostedAccount, type HostedProvider } from "../shared/hosted-accounts";
import {
  connectRow, liveStates, pollMs, providerConnect, providerConnectCancel, providerConnectCode, providerConnectStatus,
  providerRenew, signinCodeFor, type ConnectReply,
} from "../shared/provider-connect";

type Perform = (action: () => Promise<void>, failed: (error: unknown) => void) => Promise<void>;
type Notice = { message: string; error: boolean } | null;
const message = (error: unknown, fallback: string) => error instanceof Error && error.message ? error.message : fallback;

/** Format a Unix-second expiry as a stable UTC date string (`YYYY-MM-DD`). */
export function formatExpiryDate(unixSeconds: number): string {
  return new Date(unixSeconds * 1000).toISOString().slice(0, 10);
}

/**
 * Unified inline browser/device sign-in for one hosted account across all 4
 * providers (Claude, Codex/ChatGPT, Gemini, Grok):
 * - Claude: opens authorize link + 1 code field (claude setup-token); shows
 *   `token_expires_at` ("Sign-in ends <date>") + Renew (also for legacy
 *   volume accounts).
 * - Codex (ChatGPT): opens device-code link + copyable `user_code`
 *   (`needs_code: false`, zero paste; polls automatically until ready) +
 *   Reconnect.
 * - Gemini: opens Google authorize link + 1 code field + Reconnect.
 * - Grok: opens xAI device-code link + copyable `user_code`
 *   (`needs_code: false`, zero paste; polls automatically until ready) +
 *   Reconnect.
 */
export function ProviderConnect({ account, targetRevision, locked, perform, poll, active, changed, initial, onSigningIn }: {
  account: HostedAccount; targetRevision: string; locked: boolean; perform: Perform; poll: Perform;
  active: { current: boolean }; changed: () => Promise<void>; initial?: ConnectReply;
  onSigningIn?: (live: boolean) => void;
}) {
  const start = useRpc(providerConnect), renew = useRpc(providerRenew), status = useRpc(providerConnectStatus);
  const submit = useRpc(providerConnectCode), cancel = useRpc(providerConnectCancel);
  const [reply, setReply] = useState<ConnectReply | null>(initial ?? null);
  // The draft code and the attempt whose prompt it was pasted into.
  const [code, setCode] = useState<{ attempt: string; value: string } | null>(null), [field, setField] = useState(0);
  const [notice, setNotice] = useState<Notice>(null), [copyable, setCopyable] = useState(false);
  // Each start or cancel begins a new generation; an older reply is dropped.
  const generation = useRef(0);
  const request = { targetRevision, account: account.id, provider: account.provider as HostedProvider };
  const name = account.alias, provider = providerLabel(account.provider);
  const isLive = !!reply && liveStates.includes(reply.state);
  const row = connectRow(account.provider, account.status === "ready", reply);

  useEffect(() => { onSigningIn?.(isLive); }, [isLive]);
  useEffect(() => () => { onSigningIn?.(false); }, []);

  const adopt = async (next: ConnectReply, at: number) => {
    if (!active.current || at !== generation.current) return;
    setReply(next);
    if (next.state === "ready") {
      setNotice({ message: `${name} is ready${next.subscription_type ? ` (${next.subscription_type})` : ""}.`, error: false });
      await changed();
    } else if (next.state === "expired" || next.state === "failed") setNotice(null);
  };
  const begin = (useRenew = false) => perform(async () => {
    const at = ++generation.current;
    setNotice(null); setCopyable(false);
    try { await adopt(await (useRenew ? renew(request) : start(request)), at); }
    catch (error) {
      if (!message(error, "").includes("already open")) throw error;
      // An earlier sign-in is still open (Setup reloaded mid-sign-in): resume it.
      await adopt(await status(request), at);
    }
  }, error => setNotice({ message: message(error, "Could not start the sign-in."), error: true }));

  useEffect(() => {
    if (!reply || !liveStates.includes(reply.state)) return;
    const at = generation.current;
    const timer = setTimeout(() => void poll(async () => adopt(await status(request), at),
      // A missed poll is retried on the next tick; the runner's deadline ends the sign-in.
      () => setReply(current => current && { ...current })), pollMs);
    return () => clearTimeout(timer);
  }, [reply]);

  const open = () => {
    const url = reply?.url;
    if (url) void openExternalUrl(url).catch(() => {
      setCopyable(true);
      setNotice({ message: `Could not open the ${provider} sign-in page. Copy the link and open it in your browser.`, error: true });
    });
  };
  const attempt = reply?.attempt;
  // A draft belongs to one attempt's code prompt: it is dropped when that
  // prompt ends or another attempt replaces it, and is never sent to another.
  const draft = code && code.attempt === attempt && row.action === "paste" ? code.value : "";
  const parsed = signinCodeFor(account.provider).safeParse(draft);
  useEffect(() => { setCode(null); setField(v => v + 1); }, [row.action === "paste", attempt]);

  const isClaude = account.provider === "claude";
  const expiryText = isClaude && account.token_expires_at
    ? `Sign-in ends ${formatExpiryDate(account.token_expires_at)}`
    : undefined;
  const readyActionLabel = isClaude ? `Renew ${name}` : `Reconnect ${name}`;
  const readyHint = isClaude
    ? (expiryText
      ? `${expiryText}. Renew to issue a fresh sign-in token; the current one stays until the new one is checked.`
      : "Legacy volume sign-in. Renew to switch to a fresh sign-in token; the current one stays until the new one is checked.")
    : `${name} is ready. Sign in again to replace its subscription; the current one stays until the new one is checked.`;

  return <View>
    {row.action === "connect" && <SettingsAction label={`${name} needs sign-in. Sign in with its ${provider} subscription in your browser.`}
      actionLabel={`Sign in ${name}`} disabled={locked} onPress={() => void begin(false)} />}
    {row.state === "ready" && <>
      {expiryText && <SettingsRow label={expiryText} />}
      <SettingsAction label={readyHint} actionLabel={readyActionLabel} disabled={locked} onPress={() => void begin(true)} />
    </>}
    {row.state !== "idle" && row.state !== "ready" && <SettingsRow label={`${name}: ${row.label}`} />}
    {reply?.state === "waiting_for_browser" && reply.user_code && <>
      <SettingsRow label={`Device code: ${reply.user_code}`}
        hint={`Open the ${account.provider === "codex" ? "ChatGPT" : provider} sign-in page below and enter this code. Setup checks automatically until sign-in finishes.`} />
      <SettingsAction label={`Copy device code ${reply.user_code}`} actionLabel="Copy code"
        onPress={() => void copyText(reply.user_code!).then(
          () => setNotice({ message: "Device code copied.", error: false }),
          () => setNotice({ message: "Cannot copy to the clipboard.", error: true }),
        )} />
    </>}
    {(row.action === "open" || row.action === "paste") && <SettingsAction label={`Open the ${provider} sign-in page for ${name}.`}
      actionLabel={`Open ${provider} sign-in`} onPress={open} />}
    {copyable && reply?.url && <SettingsAction label={`Copy the ${provider} sign-in link for ${name}.`} actionLabel="Copy sign-in link"
      onPress={() => void copyText(reply.url!).then(() => setNotice({ message: "Link copied.", error: false }), () => undefined)} />}
    {row.action === "paste" && <>
      <SettingsInput key={`code-${field}`} label="Paste code" initialValue="" secureTextEntry disabled={locked}
        hint={`The code ${provider} shows after you approve. It is used once and not saved.`}
        onChangeText={(value: string) => attempt && setCode({ attempt, value })} />
      <SettingsAction label={`Send the code to the sign-in for ${name}.`} actionLabel="Submit code" disabled={locked || !parsed.success}
        onPress={() => parsed.success && attempt && void perform(async () => {
          const at = generation.current;
          // Clear the field before the request: the code is single-use either way.
          setCode(null); setField(v => v + 1);
          await adopt(await submit({ ...request, attempt, code: parsed.data }), at);
        }, error => setNotice({ message: message(error, "The code was not accepted. Try again."), error: true }))} />
    </>}
    {row.action === "retry" && <SettingsAction label={`${name}: ${row.label}`} actionLabel="Try again" disabled={locked} onPress={() => void begin(account.status === "ready")} />}
    {row.cancel && <SettingsAction label={`Close the sign-in for ${name} without changing the account.`} actionLabel="Cancel sign-in" disabled={locked}
      onPress={() => {
        // Drop any read already in flight: its reply belongs to the cancelled attempt.
        ++generation.current;
        void perform(async () => {
          const at = ++generation.current;
          const result = await cancel(attempt ? { ...request, attempt } : request);
          if (!active.current) return;
          // Still running because its login was already saved: it goes on to
          // its result, which the row keeps polling for.
          if (liveStates.includes(result.state)) {
            await adopt(result, at);
            if (active.current) setNotice({ message: `The sign-in for ${name} had already saved its login and was not cancelled.`, error: false });
            return;
          }
          // This cancel finished the attempt and has its result (it names the
          // attempt): show that result.
          if (result.attempt && (result.state === "ready" || result.state === "failed" || result.state === "expired")) {
            await adopt(result, at);
            if (result.state !== "ready" && active.current) await changed();
            return;
          }
          // Stopped by this cancel, or already ended (finished by another read
          // or window): the row shows the account as stored, which for a
          // cancelled reconnect is the previous login.
          setReply(null); setCopyable(false);
          setNotice({ message: result.state === "cancelled" ? `The sign-in for ${name} is closed.`
            : `The sign-in for ${name} has ended. The account is shown as it is now.`, error: false });
          await changed();
        }, error => {
          setNotice({ message: message(error, "Could not close the sign-in."), error: true });
          // The sign-in is still open: keep reading it.
          setReply(current => current && { ...current });
        });
      }} />}
    {notice && <View accessibilityLiveRegion="polite">
      {notice.error ? <SettingsRow label={`Sign-in for ${name}`} error={notice.message} /> : <SettingsRow label={notice.message} />}
    </View>}
  </View>;
}

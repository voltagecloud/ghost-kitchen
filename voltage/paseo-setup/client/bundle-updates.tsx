import { useRpc, openExternalUrl } from "@getpaseo/plugin/client";
import { copyText, SettingsAction, SettingsCard, SettingsRow } from "@getpaseo/plugin/client/ui";
import { useEffect, useRef, useState } from "react";
import release from "../shared/release.json";
import { checkBundleUpdate, checkedRelease } from "../shared/updates";

const releases = "https://github.com/voltagecloud/ghost-kitchen/releases";
const checkLifetime = 5 * 60_000;

export function BundleUpdates() {
  const check = useRpc(checkBundleUpdate);
  const pending = useRef(false);
  const verified = useRef<{ tag: string; revision: string; expiresAt: number } | null>(null);
  const [busy, setBusy] = useState(false);
  const [result, setResult] = useState<Awaited<ReturnType<typeof check>>>();
  const [guide, setGuide] = useState(false);
  const [feedback, setFeedback] = useState("");
  const installed = release.sourceRevision ? `buzz-cli-${release.sourceRevision.slice(0, 12)}` : "Source checkout";

  function expire() {
    verified.current = null;
    setResult(undefined);
    setFeedback("The release check expired. Check for updates again.");
  }

  useEffect(() => {
    if (result?.status !== "available") return;
    const current = verified.current;
    if (!current) return;
    const timer = setTimeout(() => {
      if (verified.current === current) expire();
    }, Math.max(0, current.expiresAt - Date.now()));
    return () => clearTimeout(timer);
  }, [result]);

  async function refresh() {
    if (pending.current) return;
    pending.current = true;
    verified.current = null;
    setBusy(true);
    setResult(undefined);
    setFeedback("");
    try {
      const next = checkBundleUpdate.output.parse(await check({}));
      if (next.status === "available") verified.current = { ...next, expiresAt: Date.now() + checkLifetime };
      setResult(next);
    } catch { setResult({ status: "unavailable" }); }
    finally { setBusy(false); pending.current = false; }
  }

  async function copyInstaller() {
    const current = verified.current;
    if (!current || result?.status !== "available" ||
        current.revision !== result.revision || current.tag !== result.tag) return;
    if (current.expiresAt <= Date.now()) {
      expire();
      return;
    }
    const { revision, tag } = current;
    const command = `bash -o pipefail -c 'gh api --hostname github.com -H "Accept: application/vnd.github.raw" "repos/voltagecloud/ghost-kitchen/contents/voltage/paseo-setup/install.sh?ref=${revision}" | GH_HOST=github.com BUZZ_SETUP_REPO=voltagecloud/ghost-kitchen bash -s -- "$@"' bash --tag ${tag} --revision ${revision}`;
    try {
      await copyText(command);
      if (verified.current === current) setFeedback("Installer command copied.");
    } catch {
      if (verified.current === current) setFeedback("Could not copy the installer command. Try copying it again.");
    }
  }

  const message = result?.status === "available" ? `Compatible update: ${result.tag}`
    : result?.status === "incompatible" ? `Available release: ${result.tag}. It declares a different Paseo version range. Check its requirements before installing.`
    : result && {
      current: "You have the latest compatible bundle for this host.",
      unavailable: "Could not verify a private release. On the personal host, check your GitHub CLI sign-in and access to voltagecloud/ghost-kitchen, then retry.",
      unsupported: "Use these steps for a private Ghost Kitchen Setup bundle on a supported personal host.",
    }[result.status];
  const compatible = !busy && checkedRelease.safeParse(result).success;
  const url = result?.status === "available" ? `${releases}/tag/${result.tag}` : releases;

  return <SettingsCard>
    <SettingsAction label={`Installed version: ${installed}`}
      actionLabel={busy ? "Checking…" : "Check for updates"} disabled={busy} onPress={refresh} />
    {message && <SettingsRow label={message} />}
    <SettingsAction label="The terminal installer checks the bundle and reloads Ghost Kitchen Setup on this host."
      actionLabel={guide ? "Hide update steps" : "Update Ghost Kitchen Setup"} onPress={() => setGuide(value => !value)} />
    {guide && <>
      <SettingsRow label={compatible
        ? "On your personal host, keep Paseo open, sign in to gh, and install jq. Run the copied command in a terminal. Wait for “Ghost Kitchen Setup … is running,” then reopen Ghost Kitchen Setup."
        : "Check for updates to enable the installer command for a verified, compatible bundle."} />
      <SettingsAction label="View the private releases and their Paseo requirements" actionLabel="Open releases"
        onPress={() => void openExternalUrl(url).catch(() => setFeedback("Could not open the release page. Visit voltagecloud/ghost-kitchen → Releases in your browser."))} />
      {compatible && <SettingsAction label="Copy the pinned installer command for your personal host" actionLabel="Copy installer command"
        onPress={copyInstaller} />}
      <SettingsRow label="If installation fails, the installer attempts to restore the previous bundle and settings. If recovery is incomplete, follow the terminal’s backup and reload instructions before retrying." />
    </>}
    {feedback && <SettingsRow label={feedback} />}
  </SettingsCard>;
}

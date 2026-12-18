import { useState } from "react";
import { Text, View } from "react-native";
import type { PluginSurfaceProps } from "@getpaseo/plugin/client";
import { SettingsAction, SettingsCard, SettingsInput, SettingsSection } from "@getpaseo/plugin/client/ui";
import { managerPattern, relayPattern } from "../shared/settings";
import release from "../shared/release.json";

const steps = ["Connect this host", "Choose an identity", "Get relay access", "Enroll your hosted daemon", "Start your first chat"] as const;

// Derive progress from the server's current state. A saved step number could
// skip an admission check after the operator rotates the gateway.
export function SetupProgress({ step, theme }: Pick<PluginSurfaceProps, "theme"> & {
  step: 1 | 2 | 3 | 4 | 5;
}) {
  const { foreground, foregroundMuted, accent, border } = theme.colors;
  const nextStep = step !== 5 ? steps[step] : null;
  return (
    <View style={{ gap: 8, paddingHorizontal: 4, paddingVertical: 8 }}>
      <Text style={{ color: foregroundMuted, fontSize: theme.fontSize?.sm ?? 13 }}>
        Step {step} of {steps.length}{nextStep ? ` · Next: ${nextStep}` : " · Final step"}
      </Text>
      <Text accessibilityRole="header" style={{ color: foreground, fontSize: theme.fontSize?.xl ?? 21, fontWeight: "600" }}>
        {steps[step - 1]}
      </Text>
      <View
        accessible
        accessibilityRole="progressbar"
        accessibilityLabel={`Setup progress: step ${step} of ${steps.length}, ${steps[step - 1]}`}
        accessibilityValue={{ min: 1, max: steps.length, now: step }}
        style={{ flexDirection: "row", gap: 5 }}
      >
        {steps.map((label, index) => (
          <View key={label} style={{ flex: 1, height: 4, borderRadius: 2, backgroundColor: index < step ? accent : border }} />
        ))}
      </View>
    </View>
  );
}

type Connection = { bundleDirectory: string; relay: string; manager: string };

function relayProblem(value: string) {
  if (!relayPattern.test(value) || !/^wss?:\/\/[^/?#\\]/.test(value))
    return "Enter a relay address beginning with wss:// or ws://.";
  try {
    const url = new URL(value);
    if (url.username || url.password) return "Remove the login details from the relay address.";
    if (url.hash) return "Remove the # and everything after it from the relay address.";
    return null;
  } catch {
    return "Check the relay host name and port.";
  }
}

// Keep the draft with the input. Closing repair or changing the settings
// revision discards both, so Save always uses the displayed directory.
export function BundleLocation({ initial, disabled, save }: {
  initial: string;
  disabled: boolean;
  save: (directory: string) => Promise<void>;
}) {
  const [directory, setDirectory] = useState(initial);
  return (
    <SettingsSection title="Bundle location">
      <SettingsInput label="Replacement bundle directory" hint={`This plugin requires revision ${release.sourceRevision}. Keep the extracted folder permanently on this personal host. For updates replace the complete matching bundle in this same folder, then choose Reload in Paseo. If the folder moved, uninstall/reinstall it first, then re-enter this path, relay and manager; the owner identity is retained.`}
        initialValue={initial} onChangeText={setDirectory} disabled={disabled} />
      <SettingsAction label="Use the matching CLI from this directory" actionLabel="Save bundle directory"
        disabled={disabled || !directory.trim()} onPress={() => save(directory)} />
    </SettingsSection>
  );
}

export function ConnectionForm({ initial, disabled, save }: {
  initial: Connection;
  disabled: boolean;
  save: (draft: Connection) => Promise<void>;
}) {
  const [folder, setFolder] = useState(initial.bundleDirectory);
  const [url, setUrl] = useState(initial.relay);
  const [key, setKey] = useState(initial.manager);
  const bundleDirectory = folder.trim();
  const relay = url.trim();
  const manager = key.trim().toLowerCase();
  const folderError = release.binarySha256 && (!bundleDirectory.startsWith("/") || bundleDirectory.length > 4096)
    ? "Use the full folder path, starting with /." : null;
  const relayError = relayProblem(relay);
  const managerError = !managerPattern.test(manager)
    ? "Use the 64 hexadecimal characters from your operator." : null;
  const next = folderError ? "Enter the full path to your Ghost Kitchen Setup folder."
    : relayError ? "Check the relay URL from your operator."
    : managerError ? "Enter the manager public key from your operator."
    : "Save on this host and choose your identity";
  const blocked = disabled || !!(folderError || relayError || managerError);
  return (
    <SettingsSection title="Personal host">
      <SettingsCard>
        {release.binarySha256 && (
          <SettingsInput label="Extracted Ghost Kitchen Setup bundle directory"
            hint="Use the folder you installed in Paseo. Keep it here for updates."
            placeholder="/Users/you/buzz-setup" initialValue={initial.bundleDirectory}
            error={folder ? folderError : null} disabled={disabled} onChangeText={setFolder} />
        )}
        <SettingsInput label="Ghost Kitchen relay URL" hint="Ask your operator for the relay address and manager public key."
          placeholder="wss://relay.example.com" initialValue={initial.relay}
          error={url ? relayError : null} disabled={disabled} onChangeText={setUrl} />
        <SettingsInput label="Sandbox manager public key" hint="This is public. Never paste a private signing key here."
          initialValue={initial.manager} error={key ? managerError : null} disabled={disabled} onChangeText={setKey} />
        <SettingsAction label={next} actionLabel="Enable setup"
          disabled={blocked} onPress={() => { if (!blocked) return save({ bundleDirectory, relay, manager }); }} />
      </SettingsCard>
    </SettingsSection>
  );
}

import type { z } from "zod";
import { accountProfile, profileFields } from "../shared/contracts";

const modelFields = [
  "claude_oauth_token",
  "anthropic_api_key",
  "codex_access_token",
  "openai_api_key",
  "openrouter_api_key",
] as const;

export type ModelField = typeof modelFields[number];
type CredentialField = typeof profileFields[number][0];
type Profile = z.infer<typeof accountProfile>;
type Draft = Partial<Record<CredentialField | "github_owner" | "paseo_github_owner", string>>;

export function isModelField(key: CredentialField): key is ModelField {
  return modelFields.some(model => model === key);
}

export function storedPresence(profile: Profile | null, key: CredentialField) {
  if (!profile) return null;
  if (!profile.stored && !key.startsWith("paseo_")) return false;
  if (isModelField(key)) return profile.models?.includes(key) ?? null;
  if (key === "git_name" || key === "git_email") return Boolean(profile[key]);
  return profile[key];
}

export function credentialPairError(draft: Draft, profileStored: boolean) {
  for (const owner of [draft.github_owner, draft.paseo_github_owner]) {
    if (owner?.trim() && !/^[a-zA-Z0-9][a-zA-Z0-9-]{0,38}$/.test(owner.trim())) return "Enter a GitHub organization or user name.";
  }
  // A stored profile updates Git name and email separately; a new one needs both.
  if (!profileStored && Boolean(draft.git_name?.trim()) !== Boolean(draft.git_email?.trim()))
    return "Enter both Git name and email for a new profile.";
  const via = draft.paseo_via_profile?.trim() ?? "";
  const token = draft.paseo_op_token?.trim() ?? "";
  if (Boolean(via) !== Boolean(token) || (via === "CLEAR") !== (token === "CLEAR"))
    return "Enter both Paseo via TOML and its dedicated vault token, or leave both blank to keep them. Use Clear to remove the pair.";
}

function vaultReferences(toml: string) {
  return Array.from(toml.matchAll(/op:\/\/([^/\r\n"'\\]+)\//gi), ([, vault]) =>
    vault.trim().replace(/%20/gi, " ").toLowerCase(),
  );
}

export function usesSandboxVault(draft: Draft) {
  // The built-in Sandbox profile uses Example Agents. A supplied Sandbox
  // profile can also identify other vaults whose tokens should stay separate.
  const agentVaults = new Set(["example agents", ...vaultReferences(draft.via_profile ?? "")]);
  return vaultReferences(draft.paseo_via_profile ?? "").some(vault => agentVaults.has(vault));
}

export function previewCredentials(
  profile: Profile,
  draft: Draft,
  options: {
    removeModels: ModelField[];
    removeDaemonVia: boolean;
    removeDaemonGithub: boolean;
    disconnectChatgpt: boolean;
    useChatgptLogin: boolean;
    replaceSigningKey: boolean;
  },
) {
  const changes = new Map<string, string>();
  const set = (key: string, present: boolean | null) => {
    changes.set(key, present === null ? "set or replace (stored status unavailable)" : present ? "replace" : "set");
  };
  for (const [key] of profileFields) {
    const value = draft[key]?.trim();
    if (
      (key === "github_token" && value === "CLEAR" && draft.github_owner?.trim()) ||
      (isModelField(key) && options.removeModels.includes(key)) ||
      (key === "paseo_github_read_token" && options.removeDaemonGithub) ||
      ((key === "paseo_via_profile" || key === "paseo_op_token") && options.removeDaemonVia) ||
      (value === "CLEAR" && (isModelField(key) || key.startsWith("paseo_")))
    ) changes.set(key, "remove");
    else if (value) {
      const owner = key === "github_token" ? draft.github_owner : key === "paseo_github_read_token" ? draft.paseo_github_owner : "";
      const owners = key === "github_token" ? profile.github_owners : profile.paseo_github_owners;
      set(key, owner?.trim() ? owners?.includes(owner.trim().toLowerCase()) ?? null : storedPresence(profile, key));
    }
  }

  const replaces = (key: ModelField) => changes.has(key) && changes.get(key) !== "remove";
  const removeIfStored = (key: ModelField) => {
    if (storedPresence(profile, key) !== false || changes.has(key)) changes.set(key, "remove");
  };
  for (const [key, other] of [
    ["claude_oauth_token", "anthropic_api_key"],
    ["anthropic_api_key", "claude_oauth_token"],
    ["codex_access_token", "openai_api_key"],
    ["openai_api_key", "codex_access_token"],
  ] as const) {
    if (replaces(key) && !replaces(other)) removeIfStored(other);
  }

  if (options.useChatgptLogin) {
    set("codex_login", profile.codex_login === true);
    removeIfStored("openai_api_key");
    removeIfStored("codex_access_token");
  } else if (options.disconnectChatgpt || (profile.codex_login && (replaces("openai_api_key") || replaces("codex_access_token")))) {
    changes.set("codex_login", "remove");
  }
  if (options.replaceSigningKey) set("git_signing_key", profile.git_signing_key);

  return [
    ...profileFields,
    ["codex_login", "ChatGPT device sign-in"],
    ["git_signing_key", "Agent Git signing key"],
  ].map(([key, label]) => [label, changes.get(key) ?? "keep"] as const);
}

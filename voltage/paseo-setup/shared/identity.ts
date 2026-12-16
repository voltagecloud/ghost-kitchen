// No zod here: the server's identity module imports this file, and it is
// bundled on its own in tests. contracts.ts builds the RPC schema from these lists.

export const identityCodes = [
  "invalid_key", "different_identity", "unsafe_directory", "unsafe_file",
  "invalid_saved_key", "storage", "host_settings", "not_configured", "busy",
  "environment_identity", "cli_start", "derive_failed", "unexpected",
] as const;
/** Why the bundled CLI that derives public keys could not start (server/buzz.ts CliStartError). */
export const identityCliCodes = [
  "cli_bundle_directory", "cli_platform", "cli_unreadable", "cli_mismatch", "cli_missing", "cli_spawn", "cli_signal", "cli_debug_logging", "cli_staging", "cli_timeout", "cli_identity_read",
] as const;
export const identityStages = ["read", "create_directory", "check_directory", "write", "sync", "publish"] as const;
/** Filesystem error codes an identity failure may report. Nothing else passes. */
export const identityErrnos = [
  "EACCES", "EPERM", "EROFS", "ENOSPC", "EDQUOT", "EIO", "ENOTDIR", "EISDIR",
  "EEXIST", "EXDEV", "ENOTSUP", "EOPNOTSUPP", "EMLINK", "ENAMETOOLONG",
  "EBUSY", "EAGAIN", "EINVAL", "EMFILE", "ENFILE", "ETIMEDOUT", "ELOOP", "ENOENT",
] as const;

/**
 * Why creating, importing or reading the owner identity failed. Only these
 * allowlisted codes leave the server: never a key, a path, a raw exception or
 * request input.
 */
export type IdentityFailure = {
  code: (typeof identityCodes)[number];
  stage?: (typeof identityStages)[number];
  errno?: (typeof identityErrnos)[number];
  /** With "cli_start": why the bundled CLI did not start. */
  cli?: (typeof identityCliCodes)[number];
};

/** A short reference to quote when asking for help, such as `storage/publish/EPERM`. */
export const identityFailureCode = ({ code, stage, errno, cli }: IdentityFailure) =>
  [code, stage, errno, cli].filter(Boolean).join("/");

const folder = "~/.config/buzz-paseo-setup";
const stages: Record<NonNullable<IdentityFailure["stage"]>, string> = {
  read: "reading the saved key",
  create_directory: "creating the identity folder",
  check_directory: "checking the identity folder",
  write: "writing the key",
  sync: "flushing the key to disk",
  publish: "saving the key file",
};

/** What the person sees for a failure. Each code has its own next step. */
export function identityFailureMessage(failure: IdentityFailure) {
  const text = {
    invalid_key: "That is not a valid Ghost Kitchen private key. Paste the whole nsec1 key, or the 64-character hex key, and try again. Nothing was saved.",
    different_identity: "This host already has a different Ghost Kitchen identity, so nothing was changed. Ghost Kitchen Setup keeps one identity per host.",
    unsafe_directory: `The identity folder ${folder} must be a real folder (not a link), owned by your user, that only you can open. Run the folder check in Troubleshoot first run in the setup guide before changing anything.`,
    unsafe_file: `The key file ${folder}/owner.key must be a regular file (not a link), owned by your user, that only you can read. Run the folder check in Troubleshoot first run in the setup guide before changing anything.`,
    invalid_saved_key: `The saved key file ${folder}/owner.key is damaged, and Ghost Kitchen Setup will not overwrite it. Restore it from a backup. Move it aside only if you still have your key to import.`,
    storage: `Could not save the identity while ${failure.stage ? stages[failure.stage] : "using the identity folder"}. Check that your home folder is writable and has free space, then try again.`,
    host_settings: "Ghost Kitchen Setup could not read this host's saved connection settings. Reload Ghost Kitchen Setup in Settings, Plugins, then try again.",
    not_configured: "Save this host's connection details before creating an identity.",
    busy: "Another identity request is running on this host. Wait for it to finish, then check whether an identity appears.",
    environment_identity: "This host supplies its Ghost Kitchen identity through BUZZ_PRIVATE_KEY, so Ghost Kitchen Setup does not save another one. If Ghost Kitchen Setup cannot read it, check that value.",
    cli_start: "Ghost Kitchen Setup derives your public key with its bundled Ghost Kitchen CLI, and that CLI did not start. Your key file is unchanged. See Troubleshoot first run in the setup guide, then try again.",
    derive_failed: "The bundled Ghost Kitchen CLI did not return a public key. Your key file is unchanged. Check that the bundle folder holds this release's complete bundle, then try again.",
    unexpected: "Ghost Kitchen Setup hit an unexpected error while saving the identity. Nothing else was changed. Reload Ghost Kitchen Setup in Settings, Plugins, then try again.",
  }[failure.code];
  return `${text} (code: ${identityFailureCode(failure)})`;
}

/** Shown when the identity request itself got no valid answer from this host. */
export const identityRequestFailed =
  "Ghost Kitchen Setup did not answer the identity request. Reload Ghost Kitchen Setup in Settings, Plugins. If an identity then appears, it was saved; otherwise try again. (code: request)";

/** Cleanup never changes the CLI outcome or requests another successful write. */
export const cliCleanupWarning = "Private temporary-file cleanup did not finish. The command outcome is unchanged. Check temporary disk access on this host; do not repeat a successful setup. (code: cli_cleanup)";

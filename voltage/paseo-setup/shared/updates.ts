import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";

// Keep in sync with paseo-plugin.json. The release-check test binds both.
export const supportedPaseo = ">=0.19.0 <0.22.0";
export const releaseTag = z.string().regex(/^buzz-cli-[0-9a-f]{12}$/);
export const releaseRevision = z.string().regex(/^[0-9a-f]{40}$/);
export const revisionPinnedInstaller = "# Supports revision-pinned updates with --revision.";

export const checkedRelease = z.object({
  status: z.literal("available"),
  tag: releaseTag,
  revision: releaseRevision,
}).refine(({ tag, revision }) => tag === `buzz-cli-${revision.slice(0, 12)}`);

export const checkBundleUpdate = defineRpc({
  name: "setup.bundle.check",
  input: z.object({}),
  output: z.discriminatedUnion("status", [
    checkedRelease,
    z.object({ status: z.enum(["current", "incompatible"]), tag: releaseTag }),
    z.object({ status: z.enum(["unavailable", "unsupported"]) }),
  ]),
});

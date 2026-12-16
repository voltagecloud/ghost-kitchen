import { execFile } from "node:child_process";
import { promisify } from "node:util";
import type { PluginServerContext } from "@getpaseo/plugin/server";
import { z } from "zod";
import release from "../shared/release.json";
import { checkBundleUpdate, releaseRevision, releaseTag, revisionPinnedInstaller, supportedPaseo } from "../shared/updates";

const repo = "repos/voltagecloud/ghost-kitchen";
const listedRelease = z.object({
  tag_name: releaseTag,
  draft: z.boolean(),
  target_commitish: releaseRevision,
  published_at: z.string().datetime(),
  assets: z.array(z.object({ name: z.string(), state: z.string(), size: z.number().int().nonnegative() })),
});
const comparison = z.object({
  status: z.enum(["ahead", "behind", "diverged", "identical"]),
  ahead_by: z.number().int().nonnegative(),
});
const releaseRef = z.object({ object: z.object({ type: z.literal("commit"), sha: releaseRevision }) });
const releaseManifest = z.object({ id: z.literal("buzz-setup"), requirements: z.object({ paseo: z.string() }) });
type UpdateStatus = z.infer<typeof checkBundleUpdate.output>;

export function registerBundleUpdates(server: PluginServerContext, signal: AbortSignal) {
  // Let gh use the personal host's existing login. Keep Ghost Kitchen credentials and
  // debug flags out of its environment and never forward stderr to the client.
  const { PATH, HOME, GH_CONFIG_DIR, XDG_CONFIG_HOME, GH_TOKEN, GITHUB_TOKEN } = process.env;
  const env = { PATH, HOME, GH_CONFIG_DIR, XDG_CONFIG_HOME, GH_TOKEN, GITHUB_TOKEN, GH_PROMPT_DISABLED: "1" };
  const exec = promisify(execFile);
  async function api(path: string, accept: string, requestSignal: AbortSignal, fields: string[] = []) {
    const { stdout } = await exec("gh", ["api", "--hostname", "github.com", "-H", `Accept: ${accept}`, ...fields, path], {
      env, timeout: 8_000, maxBuffer: 2 * 1024 * 1024, signal: requestSignal,
    });
    return stdout;
  }

  async function check(): Promise<UpdateStatus> {
    const installed = releaseRevision.safeParse(release.sourceRevision);
    if (process.env.BUZZ_PASEO_OWNER || process.env.BUZZ_AUTH_TAG || !installed.success) return { status: "unsupported" };
    const platform = release.platform === "darwin" && release.arch === "arm64" ? "macos-arm64" :
      release.platform === "linux" && release.arch === "arm64" ? "linux-aarch64" :
      release.platform === "linux" && release.arch === "x64" ? "linux-x86_64" : null;
    if (!platform) return { status: "unsupported" };
    const asset = `buzz-setup-${platform}.tar.gz`;
    const requestSignal = AbortSignal.any([signal, AbortSignal.timeout(20_000)]);
    const json = async (path: string, accept = "application/vnd.github+json", fields?: string[]): Promise<unknown> =>
      JSON.parse(await api(`${repo}/${path}`, accept, requestSignal, fields));
    try {
      const rows = z.array(z.unknown()).parse(await json("releases?per_page=30"));
      const candidates = rows.flatMap(row => {
        const parsed = listedRelease.safeParse(row);
        if (!parsed.success) return [];
        const { tag_name: tag, target_commitish: revision, draft, assets, published_at } = parsed.data;
        const uploaded = (name: string) => assets.some(item => item.name === name && item.state === "uploaded" && item.size > 0);
        if (draft || tag !== `buzz-cli-${revision.slice(0, 12)}` || !uploaded(asset) || !uploaded(`${asset}.sha256`)) return [];
        return [{ tag, revision, publishedAt: Date.parse(published_at) }];
      });

      let comparisonFailed = false;
      async function compareCandidate(candidate: (typeof candidates)[number]) {
        if (candidate.revision === installed.data) return { ...candidate, ahead: 0 };
        try {
          const { status, ahead_by: ahead } = comparison.parse(await json(
            `compare/${installed.data}...${candidate.revision}?per_page=1`,
            undefined, ["--jq", "{status,ahead_by}"],
          ));
          if (status === "ahead" && ahead > 0) return { ...candidate, ahead };
        } catch {
          comparisonFailed = true;
        }
      }

      // Releases all build from main, but publish jobs can finish out of commit order.
      // Bound simultaneous comparisons so a full release page fits within the check deadline.
      const ranked: NonNullable<Awaited<ReturnType<typeof compareCandidate>>>[] = [];
      const batchSize = 4;
      for (let offset = 0; offset < candidates.length; offset += batchSize) {
        const batch = await Promise.all(candidates.slice(offset, offset + batchSize).map(compareCandidate));
        if (requestSignal.aborted) return { status: "unavailable" };
        for (const candidate of batch) {
          if (candidate) ranked.push(candidate);
        }
      }
      ranked.sort((left, right) => right.ahead - left.ahead ||
        right.publishedAt - left.publishedAt || left.tag.localeCompare(right.tag));

      let fallback: UpdateStatus | undefined;
      for (const { tag, revision, ahead } of ranked) {
        try {
          const { object } = releaseRef.parse(await json(`git/ref/tags/${tag}`));
          if (object.sha !== revision) {
            fallback ??= { status: "unavailable" };
            continue;
          }
          if (ahead === 0) return fallback ??
            (comparisonFailed ? { status: "unavailable" } : { status: "current", tag });
          const metadata = releaseManifest.parse(await json(
            `contents/voltage/paseo-setup/paseo-plugin.json?ref=${revision}`,
            "application/vnd.github.raw+json",
          ));
          // A matching range works on every daemon this bundle supports.
          if (metadata.requirements.paseo !== supportedPaseo) {
            fallback ??= { status: "incompatible", tag };
            continue;
          }
          const installer = await api(
            `${repo}/contents/voltage/paseo-setup/install.sh?ref=${revision}`,
            "application/vnd.github.raw+json", requestSignal,
          );
          if (installer.split("\n").includes(revisionPinnedInstaller)) return { status: "available", tag, revision };
        } catch {
          if (requestSignal.aborted) return { status: "unavailable" };
        }
        fallback ??= { status: "unavailable" };
      }
      return fallback ?? { status: "unavailable" };
    } catch {
      return { status: "unavailable" };
    }
  }

  let pending: Promise<UpdateStatus> | undefined;
  server.handle(checkBundleUpdate, () => pending ??= check().finally(() => { pending = undefined; }));
}

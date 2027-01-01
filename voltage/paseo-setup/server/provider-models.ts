import type { HostedProvider, ProviderModel } from "../shared/hosted-accounts";
import { providerModel } from "../shared/hosted-accounts";
import type { PaseoExec } from "./shared-workspaces";

/** Providers that `paseo provider models` can list. Gemini and Grok have no listing. */
const LISTED: readonly HostedProvider[] = ["codex", "claude"];
const MAX_MODELS = 64;
const TIMEOUT_MS = 15_000;
const HIT_MS = 5 * 60_000;
const MISS_MS = 30_000;
const EFFORT = /^[A-Za-z0-9_-]{1,64}$/;

/**
 * The models from `paseo provider models <provider> --json`. Returns null when
 * the provider has no listing or the CLI fails, so the caller can fall back
 * to free text. Drops entries that are not valid model IDs.
 */
export async function listProviderModels(exec: PaseoExec, provider: HostedProvider): Promise<ProviderModel[] | null> {
  if (!LISTED.includes(provider)) return null;
  const { code, stdout } = await exec(["provider", "models", provider, "--json"], TIMEOUT_MS);
  if (code !== 0) return null;
  let parsed: unknown;
  try { parsed = JSON.parse(stdout); } catch { return null; }
  if (!Array.isArray(parsed)) return null;
  const models: ProviderModel[] = [];
  const seen = new Set<string>();
  for (const entry of parsed) {
    const e = entry as Record<string, unknown> | null;
    if (!e || typeof e !== "object") continue;
    const candidate: Record<string, unknown> = { id: e.id };
    if (typeof e.description === "string" && e.description) candidate.description = e.description.slice(0, 200);
    if (Array.isArray(e.thinkingOptionIds))
      candidate.efforts = [...new Set(e.thinkingOptionIds.filter((id): id is string => typeof id === "string" && EFFORT.test(id)))].slice(0, 16);
    if (typeof e.defaultThinkingOptionId === "string" && EFFORT.test(e.defaultThinkingOptionId)) candidate.default_effort = e.defaultThinkingOptionId;
    const result = providerModel.safeParse(candidate);
    if (!result.success || seen.has(result.data.id)) continue;
    seen.add(result.data.id);
    models.push(result.data);
    if (models.length >= MAX_MODELS) break;
  }
  return models.length ? models : null;
}

/**
 * A cached `listProviderModels`: a listing is kept 5 minutes, a failure 30
 * seconds, and concurrent requests for one provider share one CLI run.
 */
export function createProviderModels(exec: PaseoExec, now: () => number = Date.now) {
  const cache = new Map<HostedProvider, { until: number; models: Promise<ProviderModel[] | null> }>();
  return (provider: HostedProvider): Promise<ProviderModel[] | null> => {
    const hit = cache.get(provider);
    if (hit && now() < hit.until) return hit.models;
    const models = listProviderModels(exec, provider).catch(() => null);
    const entry = { until: Infinity, models };
    cache.set(provider, entry);
    void models.then(list => { entry.until = now() + (list ? HIT_MS : MISS_MS); });
    return models;
  };
}

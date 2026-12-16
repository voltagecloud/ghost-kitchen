import { defineRpc } from "@getpaseo/plugin";
import { z } from "zod";
import { channelId } from "./contracts";

// Owner workspaces as `buzz paseo workspace list` reports them, and the
// naming and source rules of `buzz paseo workspace create`. The CLI is the
// authority; these rules let Ghost Kitchen Setup refuse bad input before a write and
// show the directory the hosted daemon will use. test-fixtures/paseo-workspace-rules.json
// binds both implementations to the same cases.

/** Active workspaces the hosted daemon uses per owner, newest first. */
export const maxWorkspaces = 32;
/** Distinct source repositories across those workspaces. */
export const maxDistinctSources = 64;
export const maxSourcesPerWorkspace = 16;
/** UTF-8 bytes of a workspace `name` tag. */
export const maxNameBytes = 256;

/** Whether a slug is used unchanged as the daemon directory Paseo shows. */
export function literalSlug(slug: string): boolean {
  return /^[a-z0-9][a-z0-9._-]{0,63}$/.test(slug);
}

/**
 * The slug the CLI derives from a name: ASCII letters and digits, lowercased,
 * with one hyphen for each run of anything else, at most 64 characters.
 * Null when nothing readable remains. Non-ASCII letters are separators, never
 * transliterated.
 */
export function deriveSlug(name: string): string | null {
  let slug = "";
  let separator = false;
  for (const character of name) {
    if (/^[A-Za-z0-9]$/.test(character)) {
      if (separator && slug) slug += "-";
      slug += character.toLowerCase();
      separator = false;
      if (slug.length >= 64) {
        slug = slug.slice(0, 64);
        break;
      }
    } else separator = true;
  }
  slug = slug.replace(/-+$/, "");
  return slug && literalSlug(slug) ? slug : null;
}

/** The CLI's refusal for a source, or null when it accepts it. */
export function sourceError(source: string): string | null {
  const prefix = "https://github.com/";
  if (!source.startsWith(prefix)) return "source must be https://github.com/<owner>/<repo>";
  const parts = source.slice(prefix.length).split("/");
  const valid = (part: string) => part !== "." && part !== ".." && /^[A-Za-z0-9._-]+$/.test(part);
  // Non-ASCII fails the part check, so characters count as bytes here.
  if (source.length > 256 || parts.length !== 2 || !parts.every(valid))
    return "source must be at most 256 bytes and name one GitHub repository";
  return null;
}

/** UTF-8 length, without depending on Buffer or TextEncoder in the client. */
export function utf8Bytes(text: string): number {
  let bytes = 0;
  for (const character of text) {
    const point = character.codePointAt(0)!;
    bytes += point < 0x80 ? 1 : point < 0x800 ? 2 : point < 0x10000 ? 3 : 4;
  }
  return bytes;
}

/** Characters of a name that the hosted daemon shows as a workspace's Paseo label. */
export const labelChars = 64;
// Control characters and invisible format characters (bidirectional controls,
// zero-width and invisible marks), as the hosted daemon removes them. ZWNJ and ZWJ stay.
const hidden = /[\p{Cc}\u00AD\u061C\u180E\u200B\u200E\u200F\u202A-\u202E\u2060-\u2064\u2066-\u206F\uFEFF\uFFF9-\uFFFB]/gu;

/** The Paseo label the hosted daemon shows for a workspace name. */
export function paseoLabel(name: string): string {
  return [...name.replace(hidden, "")].slice(0, labelChars).join("").trim();
}

/** Why a new name for a workspace is refused, or null. */
export function renameRefusal(name: string): string | null {
  const trimmed = name.trim();
  if (!trimmed) return "Enter a workspace name.";
  if (trimmed.includes("\0")) return "A workspace name cannot contain a NUL character.";
  if (utf8Bytes(trimmed) > maxNameBytes) return `Use a workspace name of at most ${maxNameBytes} bytes.`;
  if (!paseoLabel(trimmed)) return "This name has no visible characters, so Paseo would keep showing the directory name. Type some.";
  return null;
}

/** Why a workspace's source list is refused, or null. The first problem wins. */
export function sourcesRefusal(sources: readonly string[]): string | null {
  for (const source of sources) {
    const error = sourceError(source);
    if (error) return `${source}: ${error}`;
  }
  if (sources.length > maxSourcesPerWorkspace)
    return `A workspace can have at most ${maxSourcesPerWorkspace} source repositories.`;
  return null;
}

export type ParsedSources = { sources: string[]; error: string | null };

/** One GitHub URL per line or space; duplicates collapse. */
export function parseSources(text: string): ParsedSources {
  const sources = [...new Set(text.split(/\s+/).filter(Boolean))];
  return { sources, error: sourcesRefusal(sources) };
}

/** `workspace list` skip reasons that mean the daemon's caps hide older workspaces. */
export const capReasons = { workspaces: "32 workspace cap", sources: "64 distinct source cap" } as const;

const slugSchema = z.string().min(1).max(1024).refine((value) => !value.includes("\0"));

export const workspaceRecord = z.object({
  slug: slugSchema,
  name: z.string().max(1024),
  channel: channelId,
  sources: z.array(z.string().max(256)).max(maxSourcesPerWorkspace),
  directory: z.string().min(1).max(64),
  created_at: z.number().int().nonnegative(),
});
export type WorkspaceRecord = z.infer<typeof workspaceRecord>;

export const workspacesSnapshot = z.object({
  workspaces: z.array(workspaceRecord).max(maxWorkspaces),
  /** The CLI skipped older workspaces because a cap was reached. */
  capped: z.boolean(),
  /** Workspaces the daemon retired only because their channel is archived, newest first. */
  onArchivedChannels: z.array(workspaceRecord.extend({ channel_name: z.string().max(1024) })).max(maxWorkspaces).default([]),
});
export type WorkspacesSnapshot = z.infer<typeof workspacesSnapshot>;

/** Distinct sources of every workspace except `exclude`, plus `added`. */
export function distinctSources(workspaces: readonly { slug: string; sources: readonly string[] }[], added: readonly string[], exclude?: string) {
  const all = new Set(added);
  for (const workspace of workspaces) if (workspace.slug !== exclude) workspace.sources.forEach((source) => all.add(source));
  return all.size;
}

/**
 * Why a new workspace cannot be created, or null. `workspaces` is the owner's
 * current list. A slug already used for the same channel is allowed, so a
 * create whose reply was lost can be retried; the CLI then reports it
 * unchanged, or refuses different metadata.
 */
export function createRefusal(
  input: { name: string; sources: readonly string[]; channel: string },
  workspaces: readonly { slug: string; channel: string; sources?: readonly string[] }[],
): string | null {
  const name = input.name.trim();
  if (!name) return "Enter a workspace name.";
  if (utf8Bytes(name) > maxNameBytes) return `Use a workspace name of at most ${maxNameBytes} bytes.`;
  const slug = deriveSlug(name);
  if (!slug) return "This name has no letters a to z or digits, so it cannot become a directory name. Add some.";
  const same = workspaces.find((workspace) => workspace.slug === slug);
  if (same && same.channel !== input.channel) return `You already have a workspace named ${slug} for another channel. Choose another name.`;
  const sources = sourcesRefusal(input.sources);
  if (sources) return sources;
  if (same) return null;
  if (workspaces.length >= maxWorkspaces) return capMessage;
  const counted = workspaces.map((workspace) => ({ slug: workspace.slug, sources: workspace.sources ?? [] }));
  if (distinctSources(counted, input.sources) > maxDistinctSources) return sourceCapMessage;
  return null;
}

export const capMessage = `You have ${maxWorkspaces} workspaces, the most your hosted daemon uses. Delete one in Workspaces before you create another.`;
export const sourceCapMessage = `Your workspaces can name at most ${maxDistinctSources} different source repositories together, and this would exceed that. Remove sources from a workspace first.`;
export const privacyNotice =
  "Everyone in this Ghost Kitchen community can read a workspace's name, channel ID and source repository names, even though Ghost Kitchen Setup creates it unlisted. Only channel members can read private channel content.";

export const workspacesRead = defineRpc({
  name: "setup.workspaces.read",
  input: z.object({ targetRevision: z.string() }),
  output: workspacesSnapshot,
});

export const workspaceSources = defineRpc({
  name: "setup.workspaces.sources",
  input: z.object({
    targetRevision: z.string(),
    slug: slugSchema,
    sources: z.array(z.string().max(256)).max(maxSourcesPerWorkspace),
  }),
  output: z.object({ done: z.literal(true) }),
});

export const workspaceRename = defineRpc({
  name: "setup.workspaces.rename",
  input: z.object({ targetRevision: z.string(), slug: slugSchema, name: z.string().max(1024) }),
  output: z.object({ done: z.literal(true) }),
});

export const workspaceDelete = defineRpc({
  name: "setup.workspaces.delete",
  input: z.object({ targetRevision: z.string(), slug: slugSchema }),
  output: z.object({ done: z.literal(true) }),
});

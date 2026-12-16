import type { PluginServerContext } from "@getpaseo/plugin/server";
import { z } from "zod";
import {
  capReasons,
  createRefusal,
  deriveSlug,
  distinctSources,
  maxDistinctSources,
  maxWorkspaces,
  renameRefusal,
  sourceCapMessage,
  sourcesRefusal,
  workspaceDelete,
  workspaceRename,
  workspaceSources,
  workspacesRead,
  workspacesSnapshot,
  type WorkspaceRecord,
  type WorkspacesSnapshot,
} from "../shared/workspaces";

type Result = { code: number | null; stdout: string; stderr: string };
type Run = (args: string[], input?: string, timeout?: number) => Promise<Result>;

/** What the setup server shares with the Workspaces section. */
export type WorkspacesHost = {
  /** Apply saved host settings between operations. A read first waits, bounded, for another short request. */
  sync(read?: boolean): Promise<void>;
  revision(): string;
  /** A configured target whose owner admission is confirmed. */
  ready(): boolean;
  running(): boolean;
  setBusy(busy: boolean): void;
  run: Run;
  /** A confirmed list for the target `revision`, so First workspace offers the same workspaces. */
  listed(revision: string, workspaces: WorkspaceRecord[]): void;
  /** A confirmed deletion, so First workspace stops offering it before the next read. */
  removed(revision: string, slug: string): void;
};

const unexpected = "The Ghost Kitchen CLI returned an unexpected result. Check that it supports this plugin.";
const unconfirmed = "Ghost Kitchen did not confirm the workspace change. Refresh Workspaces to see what holds, then retry.";
// Each write and its preceding read fit in Paseo's 60 s RPC limit.
const step = 25_000;

/**
 * Fixed words for a CLI refusal that names a workspace input, or null.
 * Raw CLI and relay text never reaches the client.
 */
export function workspaceRefusal(stderr: string): string | null {
  if (stderr.includes("relay_membership_required"))
    return "Ask the Ghost Kitchen operator to admit your owner public key, then check access again.";
  if (stderr.includes("owner's direct signing key"))
    return "Workspace changes need this host's owner identity, not a delegated key.";
  if (stderr.includes("unrecognized subcommand") || stderr.includes("unexpected argument"))
    return "This Ghost Kitchen Setup bundle's CLI does not support this workspace change. Install the matching bundle.";
  if (stderr.includes("already exists with different metadata"))
    return "The Ghost Kitchen CLI refused: one of your workspaces already uses this directory name with different settings. It may be listed under On archived channels, or hidden because a limit is reached. Choose another name.";
  if (stderr.includes("project is not a marked Paseo workspace"))
    return "The Ghost Kitchen CLI refused: one of your other Ghost Kitchen projects already uses this directory name. Choose another name.";
  if (stderr.includes("workspace slug must match"))
    return "The Ghost Kitchen CLI refused this directory name: it must match ^[a-z0-9][a-z0-9._-]{0,63}$.";
  for (const reason of [
    "source must be https://github.com/<owner>/<repo>",
    "source must be at most 256 bytes and name one GitHub repository",
    "at most 16 sources per workspace",
  ])
    if (stderr.includes(reason)) return `The Ghost Kitchen CLI refused a source: ${reason}.`;
  if (stderr.includes("channel must be an unarchived stream or forum"))
    return "The Ghost Kitchen CLI refused this channel: a workspace channel must be an unarchived stream or forum channel.";
  if (stderr.includes('"error":"not_found"')) return "This workspace no longer exists. Refresh Workspaces.";
  if (stderr.includes("changed concurrently") || stderr.includes("survived deletion"))
    return "The workspace changed while Ghost Kitchen saved it. Refresh Workspaces to see what holds, then retry.";
  return null;
}

/**
 * The owner's workspaces, as the hosted daemon selects them, and those it
 * retired because their channel is archived. A failed read throws; it is
 * never an empty list.
 */
export async function readWorkspaces(run: Run): Promise<WorkspacesSnapshot> {
  const { code, stdout, stderr } = await run(["paseo", "workspace", "list", "--with-archived"], "", step);
  if (code !== 0)
    throw new Error(workspaceRefusal(stderr) ?? "Could not read your workspaces from the relay. They are unknown, not absent; retry.");
  let listed;
  try {
    listed = z.object({
      workspaces: workspacesSnapshot.shape.workspaces,
      on_archived_channels: workspacesSnapshot.shape.onArchivedChannels,
    }).parse(JSON.parse(stdout));
  } catch {
    throw new Error(unexpected);
  }
  // The CLI names each skipped record on stderr; only the cap reasons are used.
  const capped = stderr.split("\n").some((line) => Object.values(capReasons).some((reason) => line.endsWith(`: ${reason}`)));
  return { workspaces: listed.workspaces, capped, onArchivedChannels: listed.on_archived_channels };
}

/**
 * Create a named workspace for First workspace and return its slug. Reads the
 * current list first, so the daemon caps and name collisions are refused
 * before any write.
 */
export async function createWorkspace(
  run: Run,
  input: { name: string; sources: string[]; channel: string; gateway: string },
  failure: (stderr: string) => string,
): Promise<string> {
  const name = input.name.trim();
  const sources = [...new Set(input.sources)];
  const { workspaces } = await readWorkspaces(run);
  const refusal = createRefusal({ name, sources, channel: input.channel }, workspaces);
  if (refusal) throw new Error(refusal);
  const slug = deriveSlug(name)!;
  const { code, stdout, stderr } = await run([
    "paseo", "workspace", "create",
    "--slug=" + slug,
    "--name=" + name,
    "--channel=" + input.channel,
    "--gateway=" + input.gateway,
    ...sources.map((source) => "--source=" + source),
  ]);
  if (code !== 0) throw new Error(workspaceRefusal(stderr) ?? failure(stderr));
  try {
    z.object({ accepted: z.literal(true) }).parse(JSON.parse(stdout));
  } catch {
    throw new Error(unexpected);
  }
  return slug;
}

export function registerWorkspaces(server: PluginServerContext, host: WorkspacesHost) {
  const claim = async (revision: string, read = false) => {
    await host.sync(read);
    if (revision !== host.revision()) throw new Error("Ghost Kitchen connection changed. Refresh before changing workspaces.");
    if (!host.ready()) throw new Error("Check your owner identity and Ghost Kitchen access before changing workspaces.");
    if (host.running()) throw new Error("A Ghost Kitchen request is already running.");
    host.setBusy(true);
  };
  const write = async (args: string[]) => {
    const { code, stderr } = await host.run(args, "", step);
    if (code !== 0) throw new Error(workspaceRefusal(stderr) ?? unconfirmed);
  };

  server.handle(workspacesRead, async ({ targetRevision }) => {
    await claim(targetRevision, true);
    try {
      const snapshot = await readWorkspaces(host.run);
      host.listed(targetRevision, snapshot.workspaces);
      return snapshot;
    } finally {
      host.setBusy(false);
    }
  });

  server.handle(workspaceSources, async ({ targetRevision, slug, sources: requested }) => {
    await claim(targetRevision);
    try {
      const sources = [...new Set(requested)];
      const refusal = sourcesRefusal(sources);
      if (refusal) throw new Error(refusal);
      const { workspaces } = await readWorkspaces(host.run);
      if (!workspaces.some((workspace) => workspace.slug === slug))
        throw new Error("This workspace no longer exists. Refresh Workspaces.");
      // An update makes this workspace the newest, so going over the cap would hide an older one.
      if (distinctSources(workspaces, sources, slug) > maxDistinctSources) throw new Error(sourceCapMessage);
      await write([
        "paseo", "workspace", "update", "--slug=" + slug,
        ...(sources.length ? sources.map((source) => "--source=" + source) : ["--clear-sources"]),
      ]);
      return { done: true as const };
    } finally {
      host.setBusy(false);
    }
  });

  // A new name changes the record's name tag only; the slug and directory stay.
  server.handle(workspaceRename, async ({ targetRevision, slug, name: requested }) => {
    await claim(targetRevision);
    try {
      const name = requested.trim();
      const refusal = renameRefusal(name);
      if (refusal) throw new Error(refusal);
      // Only a listed workspace: renaming makes it the newest, which must not bring back a hidden one.
      const { workspaces } = await readWorkspaces(host.run);
      if (!workspaces.some((workspace) => workspace.slug === slug))
        throw new Error("This workspace no longer exists. Refresh Workspaces.");
      await write(["paseo", "workspace", "update", "--slug=" + slug, "--name=" + name]);
      return { done: true as const };
    } finally {
      host.setBusy(false);
    }
  });

  server.handle(workspaceDelete, async ({ targetRevision, slug }) => {
    await claim(targetRevision);
    try {
      await write(["paseo", "workspace", "delete", "--slug=" + slug]);
      host.removed(targetRevision, slug);
      return { done: true as const };
    } finally {
      host.setBusy(false);
    }
  });
}

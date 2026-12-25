import { readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

function replaceOnce(source, marker, replacement) {
  if (source.split(marker).length !== 2) throw new Error("Review Paseo native profile adapter: " + marker);
  return source.replace(marker, replacement);
}

/** Validate the stock persistence seams before installing the adapter. */
export function patchNativeProfiles(store, persisted) {
  if (store.includes("reconcileManagedConfig")) throw new Error("Native profile patch already applied");
  const marker = "        const persisted = await loadPersistedConfigAsync(this.paseoHome, this.logger);\n        const resolved = this.reloadSource.resolve(persisted);";
  const replacement = `        const previousPersisted = await loadPersistedConfigAsync(this.paseoHome, this.logger);
        const persisted = await reconcileManagedConfig(previousPersisted);
        const resolved = this.reloadSource.resolve(persisted);
        if (JSON.stringify(persisted) !== JSON.stringify(previousPersisted)) {
            await savePersistedConfigAsync(this.paseoHome, persisted, this.logger);
        }`;
  let nextStore = 'import { reconcileManagedConfig, preserveOmittedManagedProfiles, preserveEditedNotes } from "/usr/local/lib/paseo-buzz/managed-config.mjs";\n' + replaceOnce(store, marker, replacement);
  const patchMarker = '        return this.enqueue(() => this.applySupportedPatch(pickSupportedPatchFields(MutableDaemonConfigPatchSchema.parse(typeof partial === "function" ? partial(this.current) : partial))));';
  nextStore = replaceOnce(nextStore, patchMarker, `        return this.enqueue(async () => {
            let submitted = typeof partial === "function" ? partial(this.current) : partial;
            if (Array.isArray(submitted?.agentProfiles)) {
                const persisted = await loadPersistedConfigAsync(this.paseoHome, this.logger);
                submitted = preserveOmittedManagedProfiles(this.current, submitted, persisted);
            }
            return this.applySupportedPatch(pickSupportedPatchFields(MutableDaemonConfigPatchSchema.parse(submitted)));
        });`);
  nextStore = replaceOnce(nextStore,
    "    const daemon = mergeMutableDaemonPatch(persisted.daemon, patch, persistRelayEnabled);",
    "    const daemon = preserveEditedNotes(persisted.daemon, mergeMutableDaemonPatch(persisted.daemon, patch, persistRelayEnabled), patch);");
  return { store: patchWorkerBindings(nextStore), persisted: patchPersistedSchema(persisted) };
}

// The last synchronous step in the store's rollback boundary runs only
// after all provider listeners accept the new mapping.
export function patchWorkerBindings(store) {
  const start = "            ...this.readSpeech(this.startupPersisted),\n        });";
  const applied = "                applyRollbacks.push(listener(next, previous, changeDetails));\n            }";
  const imported = 'import { recordAppliedWorkers } from "/usr/local/lib/paseo-buzz/channels/server/workspace-roster.mjs";\n';
  const initialized = replaceOnce(store, start, start + "\n        recordAppliedWorkers(this.paseoHome, this.current.providers);");
  return imported + replaceOnce(initialized, applied, applied + `
            if (!isEqualValue(previous.providers, next.providers)) {
                recordAppliedWorkers(this.paseoHome, next.providers);
            }`);
}

function patchPersistedSchema(persisted) {
  const schemaMarker = "agentProfiles: z.array(AgentProfileSchema).optional(),";
  return replaceOnce(persisted, schemaMarker, schemaMarker + `
        buzzManagedAgentProfiles: z.object({
            version: z.literal(1),
            owner: z.string(),
            profiles: z.array(z.object({
                id: z.string(), agent: z.string(), defaultName: z.string(), notesSeeded: z.boolean().optional(), enrollment: z.string().optional(),
            }).strict()).max(64),
            assistants: z.array(z.object({
                id: z.string(), owner: z.string(),
            }).strict()).optional(),
            retired: z.array(z.object({
                id: z.string(), owner: z.string(), agent: z.string(),
            }).strict()).optional(),
        }).strict().optional(),`);
}

/** Validate both stock compilation trees before changing either one. */
export function patchPackageRoots(roots) {
  const changes = roots.map((root, index) => {
    const store = path.join(root, "daemon-config-store.js");
    const persisted = path.join(root, "persisted-config.js");
    const schema = readFileSync(persisted, "utf8");
    // The supervisor tree carries persisted-config but no DaemonConfigStore.
    return index === 0
      ? { store, persisted, next: patchNativeProfiles(readFileSync(store, "utf8"), schema) }
      : { persisted, next: { persisted: patchPersistedSchema(schema) } };
  });
  for (const { store, persisted, next } of changes) {
    if (store) writeFileSync(store, next.store);
    writeFileSync(persisted, next.persisted);
  }
}

// Resolve before Paseo chooses the provider's mode, model and tool policy.
// The next native turn revalidates the stored provider, including after restart,
// and continues in the same visible chat on a confirmed subscription limit.
export function patchAssistantRoutingSources(createSource, managerSource) {
  if (createSource.includes("assistantRouter.create")) {
    throw new Error("Assistant routing create patch already applied");
  }
  if (managerSource.includes("assistantRouter.prepareTurn") || managerSource.includes("assistantRouter.checkTurn")) {
    throw new Error("Assistant routing manager patch already applied");
  }
  const load = 'import { assistantRouter } from "/usr/local/lib/paseo-buzz/assistant-routing.mjs";\n';
  const nextCreate = replaceOnce(createSource,
    "export async function createAgentCommand(dependencies, input) {",
    `export async function createAgentCommand(dependencies, input) {
    return assistantRouter.create(input, (native) => createNativeAgentCommand(dependencies, native));
}
async function createNativeAgentCommand(dependencies, input) {`);
  const permission = `    async respondToPermission(agentId, requestId, response) {
        const agent = this.requireAgent(agentId);`;
  const guarded = replaceOnce(managerSource, permission,
    `    normalizeAssistantPersistence(handle, config) {
        return normalizePersistenceForConfig(handle, config);
    }
${permission}
        if (agent.labels?.["buzz.assistant"] !== undefined &&
            (agent.assistantSwitching || !agent.pendingPermissions.has(requestId))) {
            throw new Error("Permission request is no longer pending");
        }`);
  const nextManager = replaceOnce(guarded,
    "            this.trackPendingSubmittedPrompt(options, effectivePrompt);",
    `            if (agent.labels?.["buzz.assistant"] !== undefined) {
                await assistantRouter.prepareTurn(this, agent, {
                    options,
                    isCanceled: () => pendingRun.settled,
                    createCanceledError: () => new AgentTurnStartCanceledError(),
                });
                if (pendingRun.settled) throw new AgentTurnStartCanceledError();
            }
            this.trackPendingSubmittedPrompt(options, effectivePrompt);`);
  return { create: load + nextCreate, manager: load + nextManager };
}

export function patchAssistantRouting(root) {
  const create = path.join(root, "agent/create-agent/create.js");
  const manager = path.join(root, "agent/agent-manager.js");
  const patched = patchAssistantRoutingSources(readFileSync(create, "utf8"), readFileSync(manager, "utf8"));
  writeFileSync(create, patched.create);
  writeFileSync(manager, patched.manager);
}

// Stock desktop and mobile share ProviderCatalogSession. Limit only that
// catalog, never isProviderVisibleToClient (also used for live/legacy chats).
export function patchHostedPicker(root) {
  const load = 'import { picker, isPicker } from "/usr/local/lib/paseo-buzz/channels/server/picker.mjs";\n';
  const patch = (file, replacements, prefix = "") => {
    const target = path.join(root, file);
    let text = readFileSync(target, "utf8");
    for (const [before, after] of replacements) text = replaceOnce(text, before, after);
    writeFileSync(target, prefix + text);
  };

  // Client type is presentation metadata, never evidence of authorization.
  // Associate it with the socket, since one session can serve multiple clients.
  patch("websocket-server.js", [
    ["session.updateClientCapabilities(clientCapabilities, ws, appVersion);",
      "session.updateClientCapabilities(clientCapabilities, ws, appVersion, clientType);"],
    ["existing.session.updateClientCapabilities(newClientCapabilities, ws, newAppVersion);",
      "existing.session.updateClientCapabilities(newClientCapabilities, ws, newAppVersion, message.clientType);"],
  ]);
  patch("session.js", [
    ["updateClientCapabilities(capabilities, source, appVersion = this.appVersion) {",
      "updateClientCapabilities(capabilities, source, appVersion = this.appVersion, clientType) {"],
    ["this.clientSources.set(source, {", "this.clientSources.set(source, { clientType,"],
    ["async createSessionAgent(msg, agentId, onAgentReady, preResolvedPrompt) {",
      `usesHostedPicker() {
        const type = this.clientSources.get(this.delivery.currentSource)?.clientType;
        return type === "browser" || type === "mobile";
    }
    async createSessionAgent(msg, agentId, onAgentReady, preResolvedPrompt) {
        if (this.usesHostedPicker()) picker.requireChoice(msg.config);`],
    ["listDraftControls: (config) => this.agentManager.listDraftControls(config),",
      `useHostedPicker: () => this.usesHostedPicker(),
                listDraftControls: (config) => isPicker(config.provider)
                    ? { controls: [], options: {} } : this.agentManager.listDraftControls(config),`],
  ], load);
  patch("session/provider/provider-catalog-session.js", [
    ["this.host.publishSnapshot(() => {",
      `this.host.publishSnapshot(() => {
                if (this.host.useHostedPicker()) return null;`],
    ["const snapshot = this.visibleSnapshot(this.providerSnapshotManager.getSnapshot(cwd));",
      `const snapshot = this.host.useHostedPicker()
            ? { cwd: cwd ?? GLOBAL_PROVIDER_SNAPSHOT_KEY, ...await picker.snapshot(cwd) }
            : this.visibleSnapshot(this.providerSnapshotManager.getSnapshot(cwd));`],
  ], load + 'import { GLOBAL_PROVIDER_SNAPSHOT_KEY } from "../../agent/provider-snapshot-manager.js";\n');
  // Resolve against the server-selected workspace, before assistant routing.
  patch("agent/create-agent/create.js", [
    ["return assistantRouter.create(input,", "return assistantRouter.create(await picker.resolve(input, dependencies.agentManager),"],
    ["config: sessionConfig,\n        createOptions: {",
      "config: sessionConfig,\n        createOptions: {\n            verifyRecipient: input.verifyRecipient,"],
  ], load);
  const acquisition = `const client = await this.requireAvailableClient({
            provider: storedConfig.provider,
        });`;
  patch("agent/agent-manager.js", [
    [acquisition, acquisition + "\n        options?.verifyRecipient?.(storedConfig.provider, client);"],
  ]);
}

if (process.argv[1] && fileURLToPath(import.meta.url) === path.resolve(process.argv[1])) {
  const root = process.argv[2] ?? "/usr/local/lib/node_modules/@getpaseo/server/dist/server/server";
  patchPackageRoots([root, path.resolve(root, "../../src/server")]);
  patchAssistantRouting(root);
  patchHostedPicker(root);
}

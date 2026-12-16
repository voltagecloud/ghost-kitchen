// Extend the pinned Paseo catalog at build time. Omitted name keeps the stock response.
import { readFileSync, writeFileSync } from "node:fs";

const file = process.argv[2] ?? "/usr/local/lib/node_modules/@getpaseo/server/dist/server/server/agent/tools/paseo-tools.js";
const source = readFileSync(file, "utf8");
const original = `        description: "List active workspaces.",
        inputSchema: { includeBackground: z.boolean().optional().default(false) },
        outputSchema: { workspaces: z.array(WorkspaceAutomationSummarySchema) },
    }, async ({ includeBackground = false }) => {`;
const named = `        description: "List active workspaces. Supply name to match an exact workspace title, project display name or directory slug.",
        inputSchema: { includeBackground: z.boolean().optional().default(false), name: z.string().trim().min(1).optional() },
        outputSchema: { workspaces: z.array(WorkspaceAutomationSummarySchema) },
    }, async ({ includeBackground = false, name }) => {`;
const listing = `        const workspaces = (await options.workspaceRegistry.listActive())
            .filter((workspace) => !workspace.archivedAt && (includeBackground || !workspace.background))
            .map(toWorkspaceAutomationSummary)`;
const filtered = `        const projects = name && options.projectRegistry ? await options.projectRegistry.list() : [];
        const matchingProjects = new Set(projects
            .filter((project) => !project.archivedAt && resolveProjectDisplayName(project) === name)
            .map((project) => project.projectId));
        const workspaces = (await options.workspaceRegistry.listActive())
            .filter((workspace) => !workspace.archivedAt && (includeBackground || !workspace.background))
            .filter((workspace) => name === undefined || workspace.title === name ||
                workspaceDirectoryName(workspace.cwd) === name || matchingProjects.has(workspace.projectId))
            .map(toWorkspaceAutomationSummary)`;
if (source.split(original).length !== 2 || source.split(listing).length !== 2) {
  throw new Error("Review the list_workspaces adapter for this Paseo version");
}
const imports = 'import { basename as workspaceDirectoryName } from "node:path";\n' +
  'import { resolveProjectDisplayName } from "../../workspace-registry.js";\n';
writeFileSync(file, imports + source.replace(original, named).replace(listing, filtered));

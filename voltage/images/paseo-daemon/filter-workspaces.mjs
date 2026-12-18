// Extend the pinned Paseo catalog at build time. Omitted name keeps the stock response.
import { readFileSync, writeFileSync } from "node:fs";

const file = process.argv[2] ?? "/usr/local/lib/node_modules/@getpaseo/server/dist/server/server/agent/tools/paseo-tools.js";
const source = readFileSync(file, "utf8");
const original = `        description: "List active workspaces as compact summaries. Supports search query, projectId, and cwd filtering, bounded by limit (default 20, max 100).",
        inputSchema: {
            query: z
                .string()
                .optional()
                .describe("Search query ranked across workspace name, title, branch, project, directory path, workspaceId, labels, and metadata."),`;
const named = `        description: "List active workspaces as compact summaries. Supports search query, projectId, cwd, and exact name filtering, bounded by limit (default 20, max 100).",
        inputSchema: {
            name: z.string().trim().min(1).optional().describe("Match an exact workspace title, project display name, or directory slug."),
            query: z
                .string()
                .optional()
                .describe("Search query ranked across workspace name, title, branch, project, directory path, workspaceId, labels, and metadata."),`;
const handler = `    }, async ({ query, projectId, cwd, includeBackground = false, limit = 20 }) => {
        const result = await getWorkspaceDirectory().queryWorkspaces({
            query: query?.trim() || undefined,
            projectId: projectId?.trim() || undefined,
            cwd: cwd?.trim() || undefined,
            includeBackground,
            limit,
        });
        return {
            content: [],
            structuredContent: ensureValidJson({
                workspaces: result.workspaces.map(toWorkspaceMcpListItem),
                totalCount: result.totalCount,
                hasMore: result.hasMore,
            }),
        };
    });`;
const filtered = `    }, async ({ name, query, projectId, cwd, includeBackground = false, limit = 20 }) => {
        const result = await getWorkspaceDirectory().queryWorkspaces({
            query: query?.trim() || undefined,
            projectId: projectId?.trim() || undefined,
            cwd: cwd?.trim() || undefined,
            includeBackground,
            limit: name === undefined ? limit : Number.MAX_SAFE_INTEGER,
        });
        let workspaces = result.workspaces;
        let totalCount = result.totalCount;
        let hasMore = result.hasMore;
        if (name !== undefined) {
            const projects = options.projectRegistry ? await options.projectRegistry.list() : [];
            const matchingProjects = new Set(projects
                .filter((project) => !project.archivedAt && resolveProjectDisplayName(project) === name)
                .map((project) => project.projectId));
            const matched = workspaces.filter((workspace) => {
                const dir = workspace.workspaceDirectory ?? workspace.projectRootPath ?? "";
                return workspace.title === name || workspace.name === name ||
                    (dir && workspaceDirectoryName(dir) === name) ||
                    workspace.projectDisplayName === name || matchingProjects.has(workspace.projectId);
            });
            totalCount = matched.length;
            hasMore = matched.length > limit;
            workspaces = matched.slice(0, limit);
        }
        return {
            content: [],
            structuredContent: ensureValidJson({
                workspaces: workspaces.map(toWorkspaceMcpListItem),
                totalCount,
                hasMore,
            }),
        };
    });`;
if (source.split(original).length !== 2 || source.split(handler).length !== 2) {
  throw new Error("Review the list_workspaces adapter for this Paseo version");
}
const imports = 'import { basename as workspaceDirectoryName } from "node:path";\n';
writeFileSync(file, imports + source.replace(original, named).replace(handler, filtered));

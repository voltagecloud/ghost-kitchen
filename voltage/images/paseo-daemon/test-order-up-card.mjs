// Run against the unpatched plugin from the pinned Order Up archive with
// native hosted chat replies enabled via ORDER_UP_HOSTED_CHAT_REPLIES=1.
import assert from "node:assert/strict";
import { cpSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, test } from "node:test";

const load = createRequire(join(process.env.PASEO_TEST_PREFIX, "package.json"));
const priorHostedReplies = process.env.ORDER_UP_HOSTED_CHAT_REPLIES;
process.env.ORDER_UP_HOSTED_CHAT_REPLIES = "1";
const React = load("react");
const { act, create } = load("react-test-renderer");
const dir = mkdtempSync(join(tmpdir(), "order-up-card-"));
after(() => {
  if (priorHostedReplies === undefined) delete process.env.ORDER_UP_HOSTED_CHAT_REPLIES;
  else process.env.ORDER_UP_HOSTED_CHAT_REPLIES = priorHostedReplies;
  rmSync(dir, { force: true, recursive: true });
});
for (const file of ["paseo-plugin.json", "client/run-card.tsx", "client/feedback.tsx", "client/run-notice-label.ts", "server/paseo-threads.ts", "shared/paseo-threads.ts", "server/order-up-http.ts"]) {
  cpSync(join(process.env.ORDER_UP_PLUGIN_DIR, file), join(dir, file));
}

test("entrypoint exports ORDER_UP_HOSTED_CHAT_REPLIES=1 for native hosted mode", () => {
  const entrypoint = readFileSync(join(import.meta.dirname, "entrypoint.sh"), "utf8");
  assert.match(entrypoint, /^export ORDER_UP_HOSTED_CHAT_REPLIES=1$/m);
});

test("the question wake message identifies the hosted tools and original question", async () => {
  const file = join(dir, "server.cjs");
  await load("esbuild").build({
    entryPoints: [join(dir, "server/paseo-threads.ts")], outfile: file, platform: "node", bundle: true,
    nodePaths: [join(process.env.PASEO_TEST_PREFIX, "node_modules")],
    plugins: [{ name: "paseo", setup(build) {
      build.onResolve({ filter: /^@getpaseo\/plugin/ }, ({ path }) => ({ path, namespace: "host" }));
      build.onLoad({ filter: /.*/, namespace: "host" }, () => ({
        contents: "export const defineRpc = x => x, defineSubscription = x => x, defineAgentTool = x => x;",
      }));
    } }],
  });
  const prompt = load(file).formatAssistantWakePrompt(
    { run_id: "run-2", identifier: "PA-2", title: "Parser cleanup" },
    { kind: "question", stage: "needs_you", attempt: 3, summary: "Keep strict mode?" },
    { question_id: "q-7" },
  );
  assert.match(prompt, /q-7 .*run_id=run-2, attempt=3/);
  assert.match(prompt, /order_up_read pending_questions.*order_up_write reply_question/);
  assert.doesNotMatch(prompt, /order_up_reply_question/);
});

globalThis.IS_REACT_ACT_ENVIRONMENT = true;
for (const platform of ["web", "ios", "android"]) {
  test(`${platform} keeps the question and task beside the normal composer`, async () => {
    const file = join(dir, platform + ".cjs");
    const host = {
      "react-native": `export const Text = "Text", View = "View", Pressable = "Pressable",
        StyleSheet = { create: x => x }, Platform = { OS: "${platform}", select: x => x["${platform}"] };`,
      "@getpaseo/plugin": "export const defineRpc = x => x, defineSubscription = x => x;",
      "@getpaseo/plugin/client/ui": 'export const Icon = "Icon", TextInput = "TextInput";',
      "@getpaseo/plugin/client": `const fetchSnapshot = async () => ({snapshot: globalThis.run, hostedChatReplies: true});
        export const useRpc = () => fetchSnapshot, openExternalUrl = () => {},
          useSubscription = (_, args, callback) => { globalThis.updateCard = callback; };`,
    };
    await load("esbuild").build({
      entryPoints: [join(dir, "client/run-card.tsx")], outfile: file, platform: "node", bundle: true,
      jsx: "automatic", nodePaths: [join(process.env.PASEO_TEST_PREFIX, "node_modules")],
      plugins: [{ name: "paseo", setup(build) {
        build.onResolve({ filter: /^react(\/|$)/ }, ({ path }) => ({ path: load.resolve(path), external: true }));
        build.onResolve({ filter: /^(react-native|@getpaseo\/plugin)/ }, ({ path }) => ({ path, namespace: "host" }));
        build.onLoad({ filter: /.*/, namespace: "host" }, ({ path }) => ({ contents: host[path] }));
      } }],
    });
    let Card;
    load(file).contributeRunCards({ addTimelineRenderer({ kind, Component }) {
      if (kind === "order-up-run-card") Card = Component;
      return () => {};
    } });
    globalThis.run = {
      run_id: "r", title: "Parser cleanup", stage: "needs_you", attempt: 2, latest_seq: 5,
      identifier: "PA-2", next_actions: [], attempts: [], shares: [],
      binding: { run_id: "r", owner: "owner", paseo_server_id: "home", conversation_agent_id: "chat" },
      pending_question: { run_id: "r", attempt: 2, question_id: "q-7", status: "pending", prompt: "Keep strict mode?", answer: null },
    };
    let tree;
    await act(async () => {
      tree = create(React.createElement("Thread", null,
        React.createElement(Card, { item: { data: { runId: "r" } }, theme: { colors: {} }, host: { id: "home" }, agentId: "chat" }),
        React.createElement("TextInput", { value: "existing chat draft" })));
    });
    const text = () => tree.root.findAllByType("Text").flatMap(node => node.children).join(" ");
    assert.match(text(), /Parser cleanup/);
    assert.match(text(), /Keep strict mode\?/);
    assert.match(text(), /In the original chat, send your answer with this reference/);
    assert.match(text(), /run_id=r attempt=2 question_id=q-7/);
    assert.doesNotMatch(text(), /\bReply\b/);
    assert.deepEqual(tree.root.findAllByType("TextInput").map(n => n.props.value), ["existing chat draft"]);
    await act(async () => globalThis.updateCard({ snapshot: { ...globalThis.run, latest_seq: 6, stage: "coding", pending_question: null } }));
    assert.doesNotMatch(text(), /send your answer with this reference/);
    const ready = { ...globalThis.run, stage: "pr_open", pending_question: null,
      pr_url: "https://github.com/voltagecloud/ghost-kitchen/pull/123" };
    await act(async () => globalThis.updateCard({ snapshot: { ...ready, latest_seq: 7, pr_is_draft: true } }));
    assert.match(text(), /The draft PR is open for review/);
    await act(async () => globalThis.updateCard({ snapshot: { ...ready, latest_seq: 8, pr_is_draft: false } }));
    assert.match(text(), /The PR is open for review/);
    assert.doesNotMatch(text(), /The draft PR is open for review/);
    if (readFileSync(join(dir, "shared/paseo-threads.ts"), "utf8").includes("superseded_by")) {
      await act(async () => globalThis.updateCard({ snapshot: { ...ready, latest_seq: 9, stage: "closed",
        summary: "Superseded by PA-7.", superseded_by: "r7" } }));
      assert.match(text(), /Superseded by PA-7/);
      assert.doesNotMatch(text(), /Merged PR|Needs attention/);
    }
    await act(async () => tree.unmount());
  });
}

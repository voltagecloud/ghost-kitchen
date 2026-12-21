// Hosted answers travel in the normal user turn. Retire this patch once the
// pinned plugin no longer ships a separate reply form.
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const directory = process.argv[2] ?? "/opt/paseo-buzz/order-up";
if (existsSync(join(directory, "paseo-plugin.json"))) {
  const path = join(directory, "client/run-card.tsx");
  let card = readFileSync(path, "utf8");
  // Recent plugins handle hosted replies natively. Retain the fallback for older pins.
  const serverPath = join(directory, "server/paseo-threads.ts");
  const server = readFileSync(serverPath, "utf8");
  if (card.includes("resolveRunCardReplyUi") && server.includes("ORDER_UP_HOSTED_CHAT_REPLIES")) {
    process.exit(0);
  }
  function replace(pattern, replacement) {
    const next = card.replace(pattern, replacement);
    if (next === card) throw new Error("Order Up run card changed. Review the hosted composer patch.");
    card = next;
  }
  replace("Icon, TextInput", "Icon");
  replace("  orderUpThreadRunReply,\n", "");
  replace("  const submitReply = useRpc(orderUpThreadRunReply);\n", "");
  replace(/^  const \[reply(Open|Text), .*\n/gm, "");
  replace(/  const sendReply = .*?(?=  const handleCancel = )/s, "");
  replace(/      \{pendingQ && replyOpen .*?(?=      <View style=\{\[styles.footer)/s,
    `      {pendingQ?.status === "pending" ? (
        <Text style={[styles.secondary, muted]}>
          Answer in chat below. If several tasks are waiting, include the task name.
        </Text>
      ) : null}

`);
  replace(/        \{pendingQ \? \(.*?(?=        \{prUrl \? \()/s, "");
  replace(/^  reply(Box|Input|Actions): .*\n/gm, "");
  if (/TextInput|submitReply|setReply|sendReply|orderUpThreadRunReply/.test(card) ||
      !card.includes("{view.headline}") || !card.includes("{displayTitle}")) {
    throw new Error("Expected one chat composer and a read-only task question");
  }
  // The entrypoint disables plugin agent tools. The wake message must name
  // the hosted MCP operations, or it directs the assistant to a missing tool.
  const hosted = server.replace(
    "Ask the developer or call order_up_reply_question when answered.",
    "Wait for a clear owner answer in chat. Check order_up_read pending_questions, then use order_up_write reply_question once for this exact question.",
  );
  if (hosted === server) throw new Error("Review the Order Up question wake message");
  writeFileSync(serverPath, hosted);
  writeFileSync(path, card);
}

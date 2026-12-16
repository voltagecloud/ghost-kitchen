import { readFileSync, writeFileSync } from "node:fs";

const modulePath = process.argv[2] ??
  "/usr/local/lib/node_modules/@getpaseo/server/dist/server/server/agent/providers/acp-agent.js";
let source = readFileSync(modulePath, "utf8");

function replaceOnce(target, replacement) {
  const parts = source.split(target);
  if (parts.length !== 2) throw new Error("Review the Paseo ACP prompt adapter");
  source = parts.join(replacement);
}

const attachmentImport = 'import { renderPromptAttachmentAsText } from "../prompt-attachments.js";';
replaceOnce(attachmentImport, attachmentImport +
  '\nimport { parseAgentMessages } from "../agent-messages/envelope.js";');

// Keep the marked prompt for Paseo's own timeline. Decode only the text crossing
// into the Buzz bridge, which publishes ACP text as a relay message.
replaceOnce("prompt: toACPContentBlocks(prompt),", `prompt: toACPContentBlocks(prompt).map((block) => {
                    if (this.defaultCommand[0] !== "buzz" || this.defaultCommand[1] !== "acp-bridge" ||
                        block.type !== "text") return block;
                    const messages = parseAgentMessages(block.text);
                    return messages ? { ...block, text: messages.map((message) => message.text).join("\\n\\n") } : block;
                }),`);

writeFileSync(modulePath, source);

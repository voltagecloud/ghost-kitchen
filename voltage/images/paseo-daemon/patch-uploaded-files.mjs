import { readFileSync, writeFileSync } from "node:fs";

const target = process.argv[2] ?? "/usr/local/lib/node_modules/@getpaseo/server/dist/server/server/agent/prompt-attachments.js";
const source = readFileSync(target, "utf8");
if (/resolveUploadedText|resolveSelectedUploads/.test(source)) throw new Error("Uploaded-file patch already applied.");
const marker = "export async function resolveAgentPrompt(input) {";
if (source.split(marker).length !== 2) throw new Error("Review Paseo uploaded-file resolution before upgrading.");
writeFileSync(target, 'import { resolveSelectedUploads } from "/usr/local/lib/paseo-buzz/uploaded-files.mjs";\n' + source.replace(marker, marker + "\n    input = await resolveSelectedUploads(input);"));

const acpTarget = process.argv[3] ?? "/usr/local/lib/node_modules/@getpaseo/server/dist/server/server/agent/providers/acp-agent.js";
const acpSource = readFileSync(acpTarget, "utf8");
function replaceOnce(source, marker, replacement) {
  if (source.split(marker).length !== 2) throw new Error("Review Paseo upload adapter: " + marker);
  return source.replace(marker, replacement);
}
let patched = replaceOnce(acpSource, 'function toACPContentBlocks(prompt) {', 'function toACPContentBlocks(prompt, buzzBridge = false) {');
patched = replaceOnce(patched, '        const turnId = randomUUID();\n        const messageId = options?.clientMessageId', `        const acpContent = toACPContentBlocks(prompt, this.defaultCommand[0] === "buzz" && this.defaultCommand[1] === "acp-bridge");
        const turnId = randomUUID();
        const messageId = options?.clientMessageId`);
patched = replaceOnce(patched, 'toACPContentBlocks(prompt).map(', 'acpContent.map(');
patched = replaceOnce(patched, 'function toACPContentBlocks(prompt, buzzBridge = false) {', `function toACPContentBlocks(prompt, buzzBridge = false) {
    let uploadBytes = 0;`);
patched = replaceOnce(patched, 'contentBlocks.push({ type: "text", text: block.text });', `if (buzzBridge && block._meta?.buzzUpload) {
                    const upload = block._meta.buzzUpload;
                    uploadBytes += Buffer.byteLength(upload.text, "utf8");
                    if (uploadBytes > 256 * 1024) throw new Error("Buzz prompts and attachments must fit in 256 KiB");
                    contentBlocks.push({ type: "resource", resource: { uri: "buzz-upload:" + encodeURIComponent(upload.name), mimeType: "text/plain", text: upload.text } });
                } else {
                    contentBlocks.push({ type: "text", text: block.text });
                }`);
patched = replaceOnce(patched, '.filter((block) => block.type === "text")', '.filter((block) => block.type === "text" && !block._meta?.buzzUpload)');
writeFileSync(acpTarget, patched);

// Queued messages must retain upload identity separately from notifying prose.
const envelopeTarget = process.argv[4] ?? new URL("../agent-messages/envelope.js", "file://" + acpTarget).pathname;
let envelope = readFileSync(envelopeTarget, "utf8");
envelope = replaceOnce(envelope, 'if (block.type === "image")', 'if (block.type === "image" || block._meta?.buzzUpload)');
envelope = replaceOnce(envelope, 'prompt.filter((block) => block.type === "image")', 'prompt.filter((block) => block.type === "image" || block._meta?.buzzUpload)');
writeFileSync(envelopeTarget, envelope);

// Upload limits apply per prompt. Do not coalesce independently accepted uploads.
const deliveryTarget = new URL("../agent-messages/delivery.js", "file://" + acpTarget).pathname;
let delivery = readFileSync(deliveryTarget, "utf8");
delivery = replaceOnce(delivery,
  '    return Boolean(entry.providerSwitch) || (!entry.source && isCommand(entry.prompt));',
  '    return Boolean(entry.providerSwitch) || entry.hasSelectedUpload || (!entry.source && isCommand(entry.prompt));');
delivery = replaceOnce(delivery, '        prompt: message.text,\n        source: message.source,',
  '        prompt: message.text,\n        hasSelectedUpload: message.attachments.some(resolvesSelectedUpload),\n        source: message.source,');
// A full document reader queue is temporary. Leave accepted messages in place
// so the delivery loop can retry in order as capacity becomes available.
delivery = replaceOnce(delivery,
  '                await discard(recipientId, [message], error);\n            }\n        }\n        return ready.filter',
  '                if (error instanceof DocumentReadersBusyError) break;\n                await discard(recipientId, [message], error);\n            }\n        }\n        return ready.filter');
delivery = 'import { DocumentReadersBusyError, resolvesSelectedUpload } from "/usr/local/lib/paseo-buzz/uploaded-files.mjs";\n' + delivery;
writeFileSync(deliveryTarget, delivery);

// Codex accepts image data URLs. A localImage under Paseo's private home is
// intentionally unreadable to the managed runtime, even after valid selection.
const codexTarget = process.argv[5] ?? new URL("codex-app-server-agent.js", "file://" + acpTarget).pathname;
let codex = readFileSync(codexTarget, "utf8");
const imageStart = codex.indexOf('            try {\n                const filePath = (await materializeProviderImage({');
const imageEnd = codex.indexOf('            previousTextBlock = false;', imageStart);
if (imageStart < 0 || imageEnd <= imageStart) throw new Error("Review Paseo native Codex image input.");
codex = codex.slice(0, imageStart) + '            output.push({ type: "image", url: `data:${block.mimeType};base64,${block.data}` });\n' + codex.slice(imageEnd);
writeFileSync(codexTarget, codex);

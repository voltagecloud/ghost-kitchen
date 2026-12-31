import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtemp, mkdir, writeFile, symlink, rm, readFile, truncate } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { resolveSelectedUploads } from "./uploaded-files.mjs";

// The image contract imports the patched upstream production resolver.
const resolve = process.argv[2]
  ? (await import(process.argv[2])).resolveAgentPrompt
  : resolveSelectedUploads;
const resolveAttachments = async (input) => {
  const result = await resolve({ text: "Quote the canary", ...input });
  return result.attachments ?? (Array.isArray(result.prompt) ? result.prompt.filter((block) => block.text !== "Quote the canary") : []);
};
let toACP;
if (process.argv[3]) {
  const source = await readFile(process.argv[3], "utf8");
  const start = source.indexOf("function toACPContentBlocks(prompt,");
  const end = source.indexOf("function extractPromptText(", start);
  assert.ok(start >= 0 && end > start, "review upstream ACP conversion");
  toACP = new Function(source.slice(start, end) + "; return toACPContentBlocks;")();
}
const home = await mkdtemp(path.join(os.tmpdir(), "paseo-upload-test-"));
const id = "upload_12345678-1234-1234-1234-123456789abc";
const dir = path.join(home, "uploads", id);
await mkdir(dir, { recursive: true });
const attachment = (name, data) => ({ type: "uploaded_file", id, fileName: name, mimeType: "application/octet-stream", size: Buffer.byteLength(data), path: path.join(dir, name) });
function syntheticPdf(content, padding = "") {
  const objects = [
    "<< /Type /Catalog /Pages 2 0 R >>",
    "<< /Type /Pages /Count 1 /Kids [3 0 R] >>",
    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>",
    "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
    `<< /Length ${Buffer.byteLength(content)} >>\nstream\n${content}\nendstream`,
  ];
  let pdf = "%PDF-1.4\n" + padding;
  const offsets = [];
  for (const [index, object] of objects.entries()) {
    offsets.push(String(Buffer.byteLength(pdf)).padStart(10, "0"));
    pdf += `${index + 1} 0 obj\n${object}\nendobj\n`;
  }
  return Buffer.from(pdf + [
    "xref", "0 6", "0000000000 65535 f ",
    ...offsets.map((offset) => `${offset} 00000 n `),
    "trailer", "<< /Size 6 /Root 1 0 R >>", "startxref",
    String(Buffer.byteLength(pdf)), "%%EOF", "",
  ].join("\n"));
}

try {
  for (const [name, data] of [["fresh.md", "# Fresh upload\nCanary: cobalt-otter-6381"], ["data.json", '{"canary":"amber-owl-9183"}']]) {
    await writeFile(path.join(dir, name), data);
    const input = { paseoHome: home, text: "Quote the canary", attachments: [attachment(name, data)] };
    const resolved = { attachments: await resolveAttachments(input) };
    assert.ok(resolved.attachments[0].text.includes(data));
    assert.equal(resolved.attachments[0].type, "text");
    if (toACP) {
      assert.deepEqual(toACP(resolved.attachments), resolved.attachments.map(({text}) => ({type: "text", text})));
      assert.deepEqual(toACP(resolved.attachments, true), [{ type: "resource", resource: { uri: `buzz-upload:${name}`, mimeType: "text/plain", text: data } }]);
      assert.deepEqual(toACP([{ type: "text", text: "typed prompt" }]), [{ type: "text", text: "typed prompt" }]);
    }
    if (process.argv[3]) {
      const providerURL = new URL("file://" + process.argv[3]);
      const { createAgentMessageDelivery } = await import(new URL("../agent-messages/delivery.js", providerURL));
      const { createMemoryAgentMessageQueueStore } = await import(new URL("../agent-messages/internal/memory-store.js", providerURL));
      let running = true;
      let notify;
      const captured = [];
      const delivery = createAgentMessageDelivery({
        paseoHome: home,
        store: createMemoryAgentMessageQueueStore(),
        isRunning: () => running,
        subscribe: (callback) => { notify = callback; return () => {}; },
        dispatch: async (request) => {
          assert.equal(request.admit(), true);
          captured.push(request.prompt);
          return "turn_started";
        },
        onError: (error) => { throw error; },
      });
      const first = await delivery.enqueue({ recipientId: "fixture", text: "first", attachments: input.attachments });
      const second = await delivery.enqueue({ recipientId: "fixture", text: "second", attachments: Array(8).fill(input.attachments[0]) });
      running = false;
      notify("fixture");
      await Promise.all([first.dispatched, second.dispatched]);
      assert.equal(captured.length, 2, "upload prompts remain separate turns");
      const converted = toACP(captured[0], true);
      assert.equal(toACP(captured[1], true).filter((block) => block.type === "resource").length, 8);
      assert.equal(converted.filter((block) => block.type === "resource").length, 1);
      assert.equal(converted.find((block) => block.type === "resource").resource.text, data);
      assert.ok(!converted.filter((block) => block.type === "text").some((block) => block.text.includes(data)));
      const source = await readFile(process.argv[3], "utf8");
      const start = source.indexOf("function extractPromptText(prompt)");
      const end = source.indexOf("function contentBlockToText", start);
      const extract = new Function(source.slice(start, end) + "; return extractPromptText;")();
      assert.ok(!extract(captured[0]).includes(data), "timeline excludes uploaded body");
    }
    assert.equal(input.attachments[0].type, "uploaded_file");
  }
  if (process.argv[3]) {
    const providerURL = new URL("file://" + process.argv[3]);
    const uploadURL = new URL("../../file-upload/index.js", providerURL);
    const { FileUploadStore } = await import(uploadURL);
    const { FileTransferOpcode } = await import((await import("node:module")).createRequire(uploadURL).resolve("@getpaseo/protocol/binary-frames/index"));
    const { createAgentMessageDelivery } = await import(new URL("../agent-messages/delivery.js", providerURL));
    const { createMemoryAgentMessageQueueStore } = await import(new URL("../agent-messages/internal/memory-store.js", providerURL));

    const pdf = syntheticPdf("BT /F1 12 Tf 30 250 Td (PDF canary jade-kite) Tj ET", "% PDF test padding\n".repeat(80_000));
    const workbook = path.join(dir, "workbook.xlsx");
    const macroWorkbook = path.join(dir, "macro-enabled.xlsm");
    const largeWorkbook = path.join(dir, "large.xlsx");
    const expandedWorkbook = path.join(dir, "expanded.xlsx");
    execFileSync("/usr/bin/python3", ["-I", "-c", `
from openpyxl import Workbook
from zipfile import ZipFile, ZIP_DEFLATED
import sys

book = Workbook()
book.active.title = "Résumé"
book.active["A1"] = "Excel canary"
book.active["C7"] = 12
book.create_sheet("Totals")["B2"] = "=12*2"
book.save(sys.argv[1])
with ZipFile(sys.argv[1]) as source, ZipFile(sys.argv[2], "w", ZIP_DEFLATED) as target:
    for name in source.namelist():
        data = source.read(name)
        if name == "[Content_Types].xml":
            data = data.replace(
                b"vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml",
                b"vnd.ms-excel.sheet.macroEnabled.main+xml",
            )
        target.writestr(name, data)

book = Workbook()
for row in range(1, 13):
    book.active.cell(row, 1, "a" * 30_000)
book.save(sys.argv[3])

with ZipFile(sys.argv[4], "w", ZIP_DEFLATED) as archive:
    with archive.open("oversized.xml", "w") as member:
        for _ in range(65):
            member.write(bytes(1024 * 1024))
`, workbook, macroWorkbook, largeWorkbook, expandedWorkbook]);
    const xlsx = await readFile(workbook);
    const legacy = await readFile(new URL("./test-fixtures/Legacy.xls", import.meta.url));
    const store = new FileUploadStore({ paseoHome: home });

    const selectedDocuments = [];
    for (const [name, data, mimeType, expected] of [
      ["Report.PDF", pdf, "application/pdf", ["PDF canary jade-kite"]],
      ["workbook.xlsx", xlsx, "application/octet-stream", ['"Résumé"', '"A1": "Excel canary"', '"C7": 12', '"Totals"', '"B2": "=12*2"']],
      ["Legacy.xls", legacy, "application/vnd.ms-excel", ["Legacy canary", '"B1": 17']],
      ["macro-enabled.xlsm", await readFile(macroWorkbook), "application/vnd.ms-excel.sheet.macroEnabled.12", ["Excel canary", '"B2": "=12*2"']],
    ]) {
      store.beginUpload({ requestId: name, fileName: name, mimeType, size: data.length });
      await store.receiveFrame({ requestId: name, opcode: FileTransferOpcode.FileBegin });
      for (let offset = 0; offset < data.length; offset += 128 * 1024) {
        await store.receiveFrame({
          requestId: name, opcode: FileTransferOpcode.FileChunk, payload: data.subarray(offset, offset + 128 * 1024),
        });
      }
      const response = await store.receiveFrame({ requestId: name, opcode: FileTransferOpcode.FileEnd });
      assert.equal(response.payload.error, null);
      selectedDocuments.push(response.payload.file);
      const [block] = await resolveAttachments({ paseoHome: home, attachments: [response.payload.file] });
      assert.equal(block.type, "text");
      for (const value of expected) assert.ok(block.text.includes(value), `Missing ${value} from ${name}`);
      assert.ok(!block.text.includes(home), "provider input does not include a daemon path");
      assert.equal(toACP([block], true)[0].type, "resource");
    }

    let running = true;
    let notify;
    const captured = [];
    const delivery = createAgentMessageDelivery({
      paseoHome: home, store: createMemoryAgentMessageQueueStore(),
      isRunning: () => running,
      subscribe: (callback) => { notify = callback; return () => {}; },
      dispatch: async (request) => { assert.equal(request.admit(), true); captured.push(request.prompt); return "turn_started"; },
      onError: (error) => { throw error; },
    });
    const first = await delivery.enqueue({ recipientId: "documents", text: "Read PDF", attachments: [selectedDocuments[0]] });
    const second = await delivery.enqueue({ recipientId: "documents", text: "Read Excel", attachments: selectedDocuments.slice(1) });
    running = false;
    notify("documents");
    await Promise.all([first.dispatched, second.dispatched]);
    assert.equal(captured.length, 2, "documents remain with the prompts that selected them");
    const resources = (prompt) => toACP(prompt, true).filter((block) => block.type === "resource").map((block) => block.resource);
    assert.deepEqual(resources(captured[0]).map(({uri}) => uri), ["buzz-upload:Report.PDF"]);
    assert.deepEqual(resources(captured[1]).map(({uri}) => uri), ["buzz-upload:workbook.xlsx", "buzz-upload:Legacy.xls", "buzz-upload:macro-enabled.xlsm"]);
    assert.match(resources(captured[0])[0].text, /PDF canary jade-kite/);
    assert.match(resources(captured[1])[0].text, /Excel canary/);

    // Release enough independent durable queues to fill both reader slots and
    // the bounded waiter list. Every accepted prompt must still dispatch.
    captured.length = 0;
    running = true;
    const recipients = Array.from({ length: 12 }, (_, index) => `parallel-documents-${index}`);
    const receipts = await Promise.all(recipients.map((recipientId) => delivery.enqueue({
      recipientId, text: "Read Excel", attachments: [selectedDocuments[1]],
    })));
    running = false;
    for (const recipientId of recipients) notify(recipientId);
    await Promise.race([
      Promise.all(receipts.map(({ dispatched }) => dispatched)),
      delay(20_000, undefined, { ref: false }).then(() => { throw new Error("Timed out delivering accepted document prompts."); }),
    ]);
    assert.equal(captured.length, recipients.length);
    for (const prompt of captured) assert.match(resources(prompt)[0].text, /Excel canary/);


    for (const [name, data, error] of [
      ["corrupt.pdf", Buffer.from("not a PDF"), /Could not read "corrupt.pdf"/],
      ["scan.pdf", syntheticPdf(""), /no extractable text/],
      ["renamed.xls", xlsx, /Could not read "renamed.xls"/],
      ["large.xlsx", await readFile(largeWorkbook), /exceeds 256 KiB/],
      ["expanded.xlsx", await readFile(expandedWorkbook), /Could not read "expanded.xlsx"/],
    ]) {
      await writeFile(path.join(dir, name), data);
      await assert.rejects(resolveAttachments({ paseoHome: home, attachments: [attachment(name, data)] }), error);
    }
    const oversized = path.join(dir, "oversized.pdf");
    const oversizedBytes = 20 * 1024 * 1024 + 1;
    await writeFile(oversized, "");
    await truncate(oversized, oversizedBytes);
    await assert.rejects(resolveAttachments({
      paseoHome: home, attachments: [{ ...attachment("oversized.pdf", ""), size: oversizedBytes }],
    }), /20 MiB/);
  }

  // A real PNG, padded to the size reported in the picker failure.
  const png = Buffer.concat([Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC", "base64"), Buffer.alloc(221430 - 69)]);
  await writeFile(path.join(dir, "selected.png"), png);
  let selected = { ...attachment("selected.png", png), mimeType: "image/png" };
  if (process.argv[3]) {
    const uploadURL = new URL("../../file-upload/index.js", "file://" + process.argv[3]);
    const { FileUploadStore } = await import(uploadURL);
    const { FileTransferOpcode } = await import((await import("node:module")).createRequire(uploadURL).resolve("@getpaseo/protocol/binary-frames/index"));
    const store = new FileUploadStore({ paseoHome: home });
    store.beginUpload({ requestId: "png-picker", fileName: "selected.png", mimeType: "image/png", size: png.length });
    await store.receiveFrame({ requestId: "png-picker", opcode: FileTransferOpcode.FileBegin });
    await store.receiveFrame({ requestId: "png-picker", opcode: FileTransferOpcode.FileChunk, payload: png });
    const response = await store.receiveFrame({ requestId: "png-picker", opcode: FileTransferOpcode.FileEnd });
    assert.equal(response.payload.error, null);
    selected = response.payload.file;
    assert.equal(selected.role, undefined, "file picker descriptor has no image role");
  }
  const pngInput = { paseoHome: home, text: "Read the image", attachments: [selected] };
  const normalized = await resolveSelectedUploads(pngInput);
  assert.equal(normalized.attachments.length, 0);
  assert.deepEqual(Buffer.from(normalized.images[0].data, "base64"), png);
  for (const bad of [
    { ...selected, path: path.join(home, "private.png") },
    { ...selected, size: selected.size + 1 },
    { ...selected, fileName: "../selected.png" },
    { ...selected, id: "../uploads" },
  ]) await assert.rejects(resolveSelectedUploads({ ...pngInput, attachments: [bad] }));
  await writeFile(path.join(dir, "invalid.png"), "not a PNG");
  await assert.rejects(resolveSelectedUploads({ ...pngInput, attachments: [{ ...attachment("invalid.png", "not a PNG"), mimeType: "image/png" }] }), /signature/);
  await symlink(selected.path, path.join(path.dirname(selected.path), "linked.png"));
  await assert.rejects(resolveSelectedUploads({ ...pngInput, attachments: [{ ...selected, fileName: "linked.png", path: path.join(path.dirname(selected.path), "linked.png") }] }));
  if (process.argv[3]) {
    const providerURL = new URL("file://" + process.argv[3]);
    const { createAgentMessageDelivery } = await import(new URL("../agent-messages/delivery.js", providerURL));
    const { createMemoryAgentMessageQueueStore } = await import(new URL("../agent-messages/internal/memory-store.js", providerURL));
    const { CodexAppServerAgentSession } = await import(new URL("codex-app-server-agent.js", providerURL));
    const logger = { child() { return this; }, info() {}, warn() {}, debug() {} };
    const verify = async (prompt) => {
      let blocks;
      const session = new CodexAppServerAgentSession({ cwd: home, model: "fixture", thinkingOptionId: "low" }, undefined, logger, () => { throw new Error("unexpected process spawn"); });
      // Supply an already connected app-server transport; keep startTurn and
      // its production parameter builder and image conversion intact.
      session.client = { request: async (method, params) => {
        assert.equal(method, "turn/start");
        blocks = params.input;
        return { turn: { id: "fixture-turn" } };
      } };
      session.currentThreadId = "fixture-thread";
      session.connect = async () => {};
      session.ensureThreadLoaded = async () => {};
      session.ensureHistoryIndexed = async () => {};
      await session.startTurn(prompt);
      assert.equal(blocks.filter((b) => b.type === "image").length, 1);
      assert.ok(!JSON.stringify(blocks).includes(home), "native input never references the private home");
      assert.deepEqual(Buffer.from(blocks.find((b) => b.type === "image").url.split(",")[1], "base64"), png);
    };
    await verify((await resolve(pngInput)).prompt);
    let running = true;
    let notify;
    const captured = [];
    const delivery = createAgentMessageDelivery({
      paseoHome: home, store: createMemoryAgentMessageQueueStore(),
      isRunning: () => running,
      subscribe: (callback) => { notify = callback; return () => {}; },
      dispatch: async (request) => { assert.equal(request.admit(), true); captured.push(request.prompt); return "turn_started"; },
      onError: (error) => { throw error; },
    });
    const first = await delivery.enqueue({ recipientId: "png", text: "first", attachments: [selected] });
    const second = await delivery.enqueue({ recipientId: "png", text: "second", attachments: [selected] });
    running = false;
    notify("png");
    await Promise.all([first.dispatched, second.dispatched]);
    assert.equal(captured.length, 2);
    for (const prompt of captured) await verify(prompt);
  }
  const good = attachment("fresh.md", "# Fresh upload\nCanary: cobalt-otter-6381");
  const privatePath = path.join(home, "credentials.md");
  await writeFile(privatePath, "private");
  await symlink(privatePath, path.join(dir, "linked.md"));
  for (const bad of [
    { ...good, path: privatePath },
    { ...good, path: path.join(dir, "..", "fresh.md") },
    { ...good, fileName: "../credentials.md" },
    { ...good, id: "../uploads" },
    { ...good, size: 0 },
    attachment("linked.md", "private"),
  ]) await assert.rejects(resolveAttachments({ paseoHome: home, attachments: [bad] }));
  for (const [name, data] of [["empty.md", Buffer.alloc(0)], ["large.md", Buffer.alloc(1024 * 1024 + 1)], ["invalid.md", Buffer.from([0xff])], ["binary.md", Buffer.from([0])]]) {
    await writeFile(path.join(dir, name), data);
    await assert.rejects(resolveAttachments({ paseoHome: home, attachments: [attachment(name, data)] }));
  }
  await assert.rejects(resolveAttachments({ paseoHome: home, attachments: Array(9).fill(good) }));
  await writeFile(path.join(dir, "bounded.md"), "a".repeat(1024 * 1024));
  await assert.rejects(resolveAttachments({ paseoHome: home, attachments: Array(3).fill(attachment("bounded.md", "a".repeat(1024 * 1024))) }));
  if (toACP) {
    const oversized = { type: "text", text: "large attachment", _meta: { buzzUpload: { name: "large.md", text: "ü".repeat(131_073) } } };
    const large = { type: "text", _meta: { buzzUpload: { name: "large.md", text: "ü".repeat(40_000) } } };
    assert.equal(toACP([large], true)[0].resource.text, large._meta.buzzUpload.text);
    assert.throws(() => toACP(Array(4).fill(large), true), /256 KiB/);
    assert.throws(() => toACP([oversized], true), /256 KiB/);
    assert.deepEqual(toACP([oversized]), [{ type: "text", text: "large attachment" }]);
  }
  // Existing native image path and non-upload attachments are untouched.
  const image = { ...good, role: "image" };
  const link = { type: "text", text: "file:///private/credentials" };
  const binary = { ...good, fileName: "archive.zip" };
  assert.deepEqual((await resolveSelectedUploads({ attachments: [image, link, binary] })).attachments, [image, link, binary]);
  assert.deepEqual(await resolveAttachments({ paseoHome: home, attachments: [] }), []);
} finally {
  await rm(home, { recursive: true, force: true });
}
console.log("test-uploaded-files: ok");

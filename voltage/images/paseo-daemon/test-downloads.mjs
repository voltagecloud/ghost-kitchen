// Synthetic messages only. The production transformation and save path run here.
import assert from "node:assert/strict";
import { fileBytes, fileParts, downloadItems, parseFile, saveFile, canDownload } from "./channels/shared/downloads.mjs";
import { speakerItems } from "./channels/shared/speakers.mjs";

const block = value => ["```paseo-file", JSON.stringify(value), "```"].join("\n");
const files = [
  { name: "Notes.md", text: "# Test\r\n\nCafé ☕\n" },
  { name: "Log.txt", text: "  one\ntwo\n" },
  { name: "Table.csv", text: 'Name,Count\r\n"Foo, Inc",12\r\n' },
  { name: "Report.json", text: '{ "n": 42 }\n' },
  { name: "Document.pdf", text: "Report (A) \\ Sales\n" + "A short line\n".repeat(61) },
  { name: "Totals.xlsx", rows: [["Name", "Count"], ["A&B <C>", 7], ["=1+2", "東京"]] },
];
const message = { type: "assistant_message", text: "Intro\n" + block(files[0]) + "\nMiddle\n" + block(files[5]) + "\nEnd" };
assert.equal(downloadItems(message, "streaming"), undefined);
assert.equal(downloadItems({ ...message, type: "user_message" }, "complete"), undefined);
assert.equal(downloadItems({ ...message, text: "# Normal\n\n[link](https://example.org)" }, "complete"), undefined);
const signed = { ...message, messageId: "buzz-event:" + "d".repeat(64) };
assert.equal(downloadItems(signed, "complete"), undefined);
assert.equal(speakerItems(signed).items[0].kind, "buzz-speaker");
for (const flags of [{ hidden: true }, { visible: false }]) {
  assert.equal(downloadItems({ ...message, ...flags }, "complete"), undefined);
}
for (const prefix of ["> ", "    ", "- "]) {
  assert.equal(fileParts(block(files[0]).split("\n").map(line => prefix + line).join("\n")), null);
}
assert.equal(fileParts("<span>Ready</span>\n" + block(files[0]))[1].file.name, files[0].name);
assert.equal(fileParts("Intro\n<span>\n" + block(files[0]))[1].file.name, files[0].name);
assert.equal(fileParts("<table>\n" + block(files[0]) + "\n</table>"), null);
assert.equal(fileParts("<div>\n\n" + block(files[0]))[1].file.name, files[0].name);
assert.equal(fileParts("<pre>\n" + block(files[0]) + "\n</pre>"), null);
assert.equal(parseFile('{"name":"x.txt","name":"y.txt","text":"test"}'), null);
assert.equal(parseFile('{"name":"x.txt","text":"a","te\\u0078t":"b"}'), null);
assert.equal(parseFile('{"name":"x.txt","text":"12:30"}').text, "12:30");
assert.equal(fileParts("```paseo-file\n" + " ".repeat(65536) + JSON.stringify(files[0]) + "\n```")[0].file, null);
const rendered = downloadItems(message, "complete");
assert.equal(rendered.items[0].kind, "assistant-files");
assert.deepEqual(downloadItems(JSON.parse(JSON.stringify(message)), "complete"), rendered);
assert.deepEqual(fileParts(rendered.items[0].data.text).map(p => p.file?.name ?? p.markdown),
  ["Intro\n", "Notes.md", "Middle\n", "Totals.xlsx", "End"]);
assert.equal(fileParts("~~~~\n" + message.text + "\n~~~~"), null);
const example = "  ~~~js\nx\n  ~~~\n\n";
assert.deepEqual(fileParts(example + block(files[0])).map(p => p.file?.name ?? p.markdown),
  [example, "Notes.md"]);
assert.equal(fileParts("  ~~~md\n" + block(files[0]) + "\n  ~~~"), null);
assert.equal(fileParts("  " + block(files[0])), null);
assert.equal(fileParts("<!--\n" + block(files[0]) + "\n-->"), null);
assert.equal(fileParts("```bad`info\n" + block(files[0]))[1].file.name, "Notes.md");
for (const pages of [1, 20]) {
  const text = "line\r\n".repeat(60 * pages);
  const report = parseFile(JSON.stringify({ name: "report.pdf", text }));
  assert.ok(Buffer.from(fileBytes(report)).includes("/Count " + pages + " "));
}
assert.equal(parseFile(JSON.stringify({ name: "report.pdf", text: "line\n".repeat(1200) + "\n" })), null);

const mixed = "  ~~~js\r\nx\n  ~~~\r";
assert.equal(fileParts(mixed + block(files[0]))[1].file.name, "Notes.md");
assert.equal(fileParts("Intro\r<!--\n" + block(files[0]) + "\n-->"), null);
const csv = text => parseFile(JSON.stringify({ name: "test.csv", text }));
for (const text of ["x|=1", 'x|" \uFEFF+1"', "sep=|\na|=1", "a;\uFEFF@sum", "a\t\uFEFF+1", "\uFEFF=1+2,3\r\n", 'x,"  @sum"', 'a;"b""c";-1', "a\t+1",
  '"unterminated', 'x, "=1"', 'x, "  =1";safe', 'x; "  +1",safe', 'x;"a,=2"', 'x,"a;=2"', " ".repeat(32000) + "=1",
  'a,"b\n=1+2\nc"', 'Alice,"see\r\n=HYPERLINK(1)\r\nend"', 'a\t"b\n=1\nc"']) assert.equal(csv(text), null);
for (const text of ['Name,"Doe; ""Jane"""', 'Name;"Doe, ""Jane"""',
  '"Foo; Inc",12', '"Foo";12', 'Foo,"Bar, - Greater"', '\uFEFF"a""b, +c\r\nd",12\r\n', " ".repeat(32000)]) {
  assert.deepEqual(fileBytes(csv(text)), new TextEncoder().encode(text));
}
assert.equal(parseFile('{"name":"ids.xlsx","rows":[[123456789123456789]]}'), null);
const ids = parseFile('{"name":"ids.xlsx","rows":[["123456789123456789",1.5]]}');
assert.ok(Buffer.from(fileBytes(ids)).includes("123456789123456789"));
assert.equal(parseFile(JSON.stringify({ name: "long.pdf", text: "a\n".repeat(1199) + "x".repeat(85) })), null);
assert.equal(fileParts("````md\n" + message.text + "\n````"), null);
assert.equal(fileParts(block(files[0]).slice(0, -1)), null);
assert.equal(fileParts("x".repeat(140000) + "\n" + message.text), null);
assert.equal(fileParts(Array(5).fill(block(files[0])).join("\n")), null);
assert.equal(fileParts("```paseo-file\n{\n```")[0].file, null);
for (const name of ["../file.txt", "C:\\file.txt", "x\n.txt", ".env", "file.js", "a.html", "COM1.txt",
  "readme.txt.exe", "evil\u202etxt.pdf", "a".repeat(100) + ".txt", "https://example.org/file.csv"]) {
  assert.equal(parseFile(JSON.stringify({ name, text: "test" })), null, name);
}
for (const bad of [
  { name: "Hi.txt", url: "https://example.org/" }, { ...files[0], path: "/etc" },
  { name: "a.xlsx", rows: [[{ formula: "x" }]] }, { name: "a.xlsx", rows: Array(257).fill([0]) },
  { name: "a.xlsx", rows: [["\u0000"]] }, { name: "a.xlsx", rows: [Array(40).fill("x")] },
  { name: "a.csv", text: 'A,"=HYPERLINK(1)"' }, { name: "a.json", text: "{" },
  { name: "a.pdf", text: "東京" }, { name: "a.txt", text: "a".repeat(65536) },
]) assert.equal(parseFile(JSON.stringify(bad)), null);
assert.equal(canDownload({}), false);
const names = [];
let saved, removed = 0, revoked = 0;
const host = {
  Blob, TextEncoder, document: { createElement: () => ({
    download: "", click() { assert.equal(this.href, "blob:only"); names.push(this.download); }, remove() { removed++; },
  }), body: { appendChild() {} } },
  URL: { createObjectURL(blob) { saved = blob; return "blob:only"; }, revokeObjectURL() { revoked++; } },
  setTimeout(f) { f(); },
};
for (const value of files) {
  const file = fileParts(block(value))[0].file;
  assert.equal(file.name, value.name);
  const bytes = fileBytes(file);
  if (file.ext === "pdf") {
    const document = Buffer.from(bytes).toString("ascii");
    assert.ok(document.startsWith("%PDF-"));
    assert.ok(document.includes("/Encoding /WinAnsiEncoding"));
    assert.ok(document.includes(String.raw`(Report \(A\) \\ Sales) Tj`));
  }
  else if (file.ext === "xlsx") assert.equal(Buffer.from(bytes).readUInt32LE(), 0x04034b50);
  else assert.deepEqual(bytes, new TextEncoder().encode(value.text));
  assert.equal(names.includes(value.name), false);
  saveFile(file, host);
  assert.deepEqual(new Uint8Array(await saved.arrayBuffer()), bytes);
}
assert.deepEqual(names, files.map(x => x.name));
assert.equal(removed, files.length);
assert.equal(revoked, files.length);
console.log("PASS assistant downloads, message replay, speaker ownership, bounds and exact bytes");

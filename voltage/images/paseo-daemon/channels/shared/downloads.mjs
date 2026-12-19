import { pdf, pdfLines, workbook } from "./documents.mjs";
import { markedEvent } from "./speakers.mjs";

export const FILE_KIND = "assistant-files";
export const MAX_MESSAGE = 128 * 1024;
const TYPES = {
  md: "text/markdown;charset=utf-8",
  txt: "text/plain;charset=utf-8",
  csv: "text/csv;charset=utf-8",
  json: "application/json",
  pdf: "application/pdf",
  xlsx: "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
};

const plain = value => typeof value === "string" && !/[\u0000-\u0008\u000b\u000c\u000e-\u001f\ud800-\udfff\ufffe\uffff]/u.test(value);
const validCell = v => (plain(v) && v.length <= 4096) ||
  (Number.isFinite(v) && (!Number.isInteger(v) || Number.isSafeInteger(v)));

// Inspect field prefixes without rewriting the CSV. Ignore a leading BOM
// and skip embedded separators and escaped quotes inside quoted fields.
function validCsv(text) {
  // Different spreadsheet locales use different separators. Quotes only
  // start a field after the delimiter for the current interpretation, so
  // check every interpretation for unsafe fields, even without its
  // delimiter. A separator directive can select a delimiter we did not inspect.
  if (/^\s*"?sep=/i.test(text)) return false;
  let valid = false;
  for (const delimiter of [",", ";", "\t", "|"]) {
    const result = scanFields(text, delimiter);
    if (result === "unsafe") return false;
    const used = delimiter === "," || text.includes(delimiter);
    if (used && delimiter !== "|" && result === "valid") valid = true;
  }
  return valid;
}

function scanFields(text, delimiter) {
  let syntax = "valid";
  let i = text.startsWith("\uFEFF") ? 1 : 0;
  const separator = c => c === delimiter || c === "\r" || c === "\n";
  while (i < text.length) {
    const quoted = text[i] === '"';
    if (quoted) i++;
    while (i < text.length && /\s/.test(text[i]) && (quoted || !separator(text[i]))) i++;
    // A space before a quote invalidates this dialect, but may be part
    // of a quoted value in another dialect. Still check the field prefix.
    if (!quoted && text[i] === '"') {
      syntax = "invalid";
      i++;
      while (i < text.length && /\s/.test(text[i]) && !separator(text[i])) i++;
    }
    if (/[=+@-]/.test(text[i])) return "unsafe";
    if (quoted) {
      for (;;) {
        i = text.indexOf('"', i);
        if (i === -1) return "invalid";
        i++;
        if (text[i] !== '"') break;
        i++;
      }
      while (text[i] === " ") i++;
      // An alternate dialect may be malformed. Still inspect later fields.
      if (i < text.length && !separator(text[i])) syntax = "invalid";
    }
    while (i < text.length && !separator(text[i])) {
      if (text[i] === '"') syntax = "invalid";
      i++;
    }
    i++;
  }
  return syntax;
}

// Never interpret input as a location. Restrict names to a single safe
// extension and reject reserved device names even on non-Windows clients.
export function parseFile(source) {
  if (typeof source !== "string" || source.length > 65536) return null;
  let value;
  try { value = JSON.parse(source); } catch { return null; }
  if (!value || typeof value.name !== "string" || Object.keys(value).length !== 2) return null;
  // JSON.parse collapses duplicate keys. Neither payload allows nested
  // objects, so exactly two colons outside string literals are required.
  if (source.replace(/"(?:[^"\\]|\\.)*"/g, "").split(":").length !== 3) return null;
  const { name, text, rows } = value;
  if (!/^[a-z0-9][ a-z0-9_-]{0,78}[a-z0-9_-]?\.(md|txt|csv|json|pdf|xlsx)$/i.test(name) ||
    /^(con|prn|aux|nul|com[0-9]|lpt[0-9]) *\./i.test(name) || name.includes(" .")) return null;
  const ext = name.split(".").pop().toLowerCase();
  if (ext === "xlsx") {
    if (!Array.isArray(rows) || rows.length < 1 || rows.length > 256 ||
        !rows.every(row => Array.isArray(row) && row.length && row.length <= 32 && row.every(validCell)) ||
        rows.reduce((n, row) => n + row.length, 0) > 2048) return null;
    return { name, ext, rows };
  }
  if (!plain(text)) return null;
  if (ext === "json") {
    try { JSON.parse(text); } catch { return null; }
  }
  if (ext === "pdf" && (/[^\t\n\r -~]/.test(text) || !pdfLines(text))) return null;
  // Decline formula-like CSV fields instead of mutating the requested bytes.
  // XLSX string cells are always stored as literal inline text.
  if (ext === "csv" && !validCsv(text)) return null;
  return { name, ext, text };
}

// Block tags can interrupt a paragraph. Other tags must occupy a
// complete line and cannot interrupt paragraph text.
const blockTags = new Set((
  "address article aside base basefont blockquote body caption center col colgroup dd details dialog dir div dl dt " +
  "fieldset figcaption figure footer form frame frameset h1 h2 h3 h4 h5 h6 head header hr html iframe legend li " +
  "link main menu menuitem nav noframes ol optgroup option p param search section summary table tbody td tfoot th thead title tr track ul"
).split(" "));

function startsHtmlBlock(line, paragraph) {
  const tag = /^ {0,3}<\/?([a-z][\w-]*)(?:\s|\/?>|$)/i.exec(line);
  if (!tag) return false;
  if (blockTags.has(tag[1].toLowerCase())) return true;
  return !paragraph && /^ {0,3}<\/?[a-z][\w-]*(?:\s(?:[^<>"']|"[^"]*"|'[^']*')*)?\/?>\s*$/i.test(line);
}

// Only closed, top-level fences in a completed assistant response count.
// A code example inside another Markdown fence must stay an example.
export function fileParts(text) {
  if (typeof text !== "string" || text.length > MAX_MESSAGE || !text.includes("```paseo-file")) return null;
  const parts = [];
  let hiddenUntil = null, paragraph = false;
  let fence = null, start = 0, content = 0, cursor = 0, count = 0;
  for (const line of text.matchAll(/([^\r\n]*)(?:\r\n?|\n|$)/g)) {
    const body = line[1];
    if (fence) {
      const closer = /^ {0,3}(`+|~+)[ \t]*$/.exec(body);
      if (!closer?.[1].startsWith(fence.marker)) continue;
      if (fence.file) {
        if (++count > 4) return null;
        if (start > cursor) parts.push({ markdown: text.slice(cursor, start) });
        parts.push({ file: parseFile(text.slice(content, line.index)) });
        cursor = line.index + line[0].length;
      }
      fence = null;
    } else {
      if (!hiddenUntil) {
        if (/^ {0,3}<!--/.test(body)) hiddenUntil = /-->/;
        const tag = /^ {0,3}<(pre|script|style|textarea)(?:\s|>|$)/i.exec(body);
        // Raw HTML uses explicit terminators. Ordinary HTML blocks end
        // at a blank line, even when their closing tag comes later.
        if (/^ {0,3}<\?/.test(body)) hiddenUntil = /\?>/;
        if (/^ {0,3}<!\[CDATA\[/.test(body)) hiddenUntil = /\]\]>/;
        if (/^ {0,3}<![a-z]/i.test(body)) hiddenUntil = />/;
        if (startsHtmlBlock(body, paragraph)) hiddenUntil = /^\s*$/;
        if (tag) hiddenUntil = new RegExp("</" + tag[1] + ">", "i");
      }
      if (hiddenUntil) {
        paragraph = false;
        if (hiddenUntil.test(body)) hiddenUntil = null;
        continue;
      }
      const match = /^ {0,3}(`{3,}|~{3,})/.exec(body);
      paragraph = !match && !!body.trim() && !/^ {0,3}#{1,6}(?:\s|$)/.test(body);
      if (!match || (match[1][0] === "`" && body.slice(match[0].length).includes("`"))) continue;
      fence = { marker: match[1], file: body === "```paseo-file" };
      start = line.index;
      content = start + line[0].length;
    }
  }
  if (!count) return null;
  if (cursor < text.length) parts.push({ markdown: text.slice(cursor) });
  return parts;
}

export function downloadItems(item, phase) {
  if (phase !== "complete" || item?.type !== "assistant_message" || item.hidden || item.visible === false ||
      markedEvent(item.messageId) ||
      !fileParts(item.text)) return undefined;
  return { items: [{ type: "plugin", kind: FILE_KIND, version: 1, data: { text: item.text } }] };
}

export function fileBytes(file) {
  if (file.ext === "xlsx") return workbook(file.rows);
  if (file.ext === "pdf") return pdf(file.text);
  return new TextEncoder().encode(file.text);
}

export function canDownload(host = globalThis) {
  return typeof host.document?.createElement === "function" && !!host.document.body &&
    typeof host.URL?.createObjectURL === "function" && typeof host.URL.revokeObjectURL === "function" &&
    typeof host.Blob === "function" && typeof host.TextEncoder === "function" &&
    "download" in host.document.createElement("a");
}

// Only called in the user's press handler. No server requests or persistent URLs.
export function saveFile(file, host = globalThis) {
  if (!canDownload(host)) throw new Error("Downloads require Paseo web or desktop.");
  const link = host.document.createElement("a");
  link.download = file.name;
  const url = host.URL.createObjectURL(new host.Blob([fileBytes(file)], { type: TYPES[file.ext] }));
  try {
    link.href = url;
    link.hidden = true;
    host.document.body.appendChild(link);
    link.click();
  } finally {
    link.remove();
    host.setTimeout(() => host.URL.revokeObjectURL(url), 10000);
  }
}

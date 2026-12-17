// Generate only fixed document structures. Values never become PDF operators,
// formulas, external references, ZIP paths or XML element names.
const utf8 = (s) => new TextEncoder().encode(s);

// PDF 1.4 with built-in Courier. ASCII makes every offset a byte offset.
export function pdfLines(text) {
  const lines = text.replace(/\r\n?/g, "\n").replaceAll("\t", "    ").replace(/\n$/, "").split("\n")
    .flatMap(line => line.match(/.{1,84}/g) ?? [""]);
  return lines.length <= 1200 ? lines : null;
}

export function pdf(text) {
  const lines = pdfLines(text);
  if (!lines) throw new Error("PDF exceeds 20 pages. Request a shorter file.");
  const objects = ["<< /Type /Catalog /Pages 2 0 R >>", "", "<< /Type /Font /Subtype /Type1 /BaseFont /Courier /Encoding /WinAnsiEncoding >>"];
  const pages = [];
  for (let start = 0; start < lines.length; start += 60) {
    const commands = lines.slice(start, start + 60).map(line =>
      "(" + line.replace(/[()\\]/g, "\\$&") + ") Tj T*").join("\n");
    const stream = "BT /F1 10 Tf 12 TL 54 750 Td\n" + commands + "\nET\n";
    const id = objects.length + 1;
    pages.push(id + " 0 R");
    objects.push("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] " +
      "/Resources << /Font << /F1 3 0 R >> >> /Contents " + (id + 1) + " 0 R >>",
      "<< /Length " + stream.length + " >>\nstream\n" + stream + "endstream");
  }
  objects[1] = "<< /Type /Pages /Count " + pages.length + " /Kids [" + pages.join(" ") + "] >>";
  let body = "%PDF-1.4\n";
  let offsets = "0000000000 65535 f \n";
  objects.forEach((object, index) => {
    offsets += String(body.length).padStart(10, "0") + " 00000 n \n";
    body += (index + 1) + " 0 obj\n" + object + "\nendobj\n";
  });
  const size = objects.length + 1;
  return utf8(body + "xref\n0 " + size + "\n" + offsets +
    "trailer\n<< /Size " + size + " /Root 1 0 R >>\nstartxref\n" + body.length + "\n%%EOF\n");
}

// The workbook contains five small, uncompressed UTF-8 parts. ZIP's local
// and central headers share the same CRC, size, DOS date and file name.
function archive(parts) {
  const u16 = n => [n & 255, (n >>> 8) & 255];
  const u32 = n => [...u16(n), ...u16(n >>> 16)];
  const chunks = [];
  const central = [];
  let offset = 0;
  for (const [path, xml] of Object.entries(parts)) {
    const name = utf8(path);
    const data = utf8(xml);
    let crc = -1;
    for (const byte of data) {
      crc ^= byte;
      for (let i = 0; i < 8; ++i) crc = (crc >>> 1) ^ ((crc & 1) ? 0xedb88320 : 0);
    }
    const common = [...u16(20), ...u16(0), ...u16(0), ...u16(0), ...u16(33),
      ...u32(~crc), ...u32(data.length), ...u32(data.length), ...u16(name.length), ...u16(0)];
    const header = Uint8Array.from([...u32(0x04034b50), ...common, ...name]);
    chunks.push(header, data);
    central.push(...u32(0x02014b50), ...u16(20), ...common, ...u16(0), ...u16(0),
      ...u16(0), ...u32(0), ...u32(offset), ...name);
    offset += header.length + data.length;
  }
  const count = chunks.length / 2;
  chunks.push(Uint8Array.from([...central, ...u32(0x06054b50), ...u32(0), ...u16(count),
    ...u16(count), ...u32(central.length), ...u32(offset), ...u16(0)]));
  const result = new Uint8Array(chunks.reduce((n, c) => n + c.length, 0));
  let pos = 0;
  for (const c of chunks) { result.set(c, pos); pos += c.length; }
  return result;
}

function cell(value) {
  if (typeof value === "number") return "<c><v>" + value + "</v></c>";
  const escaped = value.replace(/_(?=x[0-9a-f]{4}_)/gi, "_x005F_")
    .replaceAll("&", "&amp;").replaceAll("<", "&lt;").replaceAll(">", "&gt;").replaceAll("\r", "&#13;");
  return '<c t="inlineStr"><is><t xml:space="preserve">' + escaped + '</t></is></c>';
}

export function workbook(rows) {
  const ns = "http://schemas.openxmlformats.org/";
  const sheet = ns + "spreadsheetml/2006/main";
  const rel = ns + "officeDocument/2006/relationships";
  const type = "application/vnd.openxmlformats-officedocument.spreadsheetml.";
  const relationship = (kind, target) =>
    '<Relationships xmlns="' + ns + 'package/2006/relationships"><Relationship Id="rId1" Type="' +
    rel + '/' + kind + '" Target="' + target + '"/></Relationships>';
  return archive({
    "[Content_Types].xml": '<Types xmlns="' + ns + 'package/2006/content-types">' +
      '<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>' +
      '<Override PartName="/xl/workbook.xml" ContentType="' + type + 'sheet.main+xml"/>' +
      '<Override PartName="/xl/worksheets/sheet1.xml" ContentType="' + type + 'worksheet+xml"/></Types>',
    "_rels/.rels": relationship("officeDocument", "xl/workbook.xml"),
    "xl/workbook.xml": '<workbook xmlns="' + sheet + '" xmlns:r="' + rel +
      '"><sheets><sheet name="Sheet1" sheetId="1" r:id="rId1"/></sheets></workbook>',
    "xl/_rels/workbook.xml.rels": relationship("worksheet", "worksheets/sheet1.xml"),
    "xl/worksheets/sheet1.xml": '<worksheet xmlns="' + sheet + '"><sheetData>' +
      rows.map(row => "<row>" + row.map(cell).join("") + "</row>").join("") + "</sheetData></worksheet>",
  });
}

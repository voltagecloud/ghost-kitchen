// Thread summaries contain one bounded line of plain text. Only turn an
// explicit, complete two- or three-option list into editable reply drafts.
export function questionChoices(text) {
  // Check the source before display formatting can hide a cut at whitespace.
  if (!text || Array.from(text).length >= 280) return [];
  text = text.replace(/\s+/g, " ").trim();
  if (/(?:…|\.\.\.)$/.test(text)) return [];
  const marks = [...text.matchAll(/(?:^|\s)([A-Z]|\d+)[.)](?=\s|$)/g)];
  if (marks.length < 2 || marks.length > 3) return [];
  const labels = marks[0][1] === "A" ? "ABC" : "123";
  const choices = [];
  for (const [index, mark] of marks.entries()) {
    if (mark[1] !== labels[index]) return [];
    const raw = text.slice(mark.index + mark[0].length, marks[index + 1]?.index).trim();
    const answer = raw.replace(/\s*\(recommended\)$/i, "").trim();
    // Never splice another address or control into the viewer's reply.
    if (!answer || answer.length > 120 || /@|nostr:|\bnpub1|^\/|[\p{Cc}\p{Cf}]|\(recommended\)/iu.test(answer)) return [];
    if (choices.some((choice) => choice.answer.toLowerCase() === answer.toLowerCase())) return [];
    choices.push({ label: mark[1], answer, recommended: raw !== answer });
  }
  return choices.filter((choice) => choice.recommended).length > 1 ? [] : choices;
}

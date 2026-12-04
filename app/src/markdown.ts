/// Small markdown subset for chat replies; tolerant of half-streamed text.
export type Block =
  | { kind: "code"; lang: string; text: string }
  | { kind: "h"; level: number; text: string }
  | { kind: "ul" | "ol"; items: string[] }
  | { kind: "quote" | "p"; text: string }
  | { kind: "table"; head: string[]; rows: string[][] }
  | { kind: "hr" };

export type Inline = { t: "text" | "code" | "b" | "i"; text: string } | { t: "a"; text: string; href: string };

const cells = (l: string) => l.trim().replace(/^\||\|$/g, "").split("|").map((c) => c.trim());
const LIST = { ul: /^\s*[-*+]\s+/, ol: /^\s*\d+[.)]\s+/ };

export function blocks(src: string): Block[] {
  const lines = src.replace(/\r/g, "").split("\n");
  const out: Block[] = [];
  let i = 0;
  while (i < lines.length) {
    const l = lines[i];
    const fence = l.match(/^\s*(`{3,}|~{3,})\s*(\S*)/);
    if (fence) {
      const body: string[] = [];
      for (i++; i < lines.length && !lines[i].trim().startsWith(fence[1]); i++) body.push(lines[i]);
      i++; // closing fence; an unclosed one runs to the end while streaming
      out.push({ kind: "code", lang: fence[2], text: body.join("\n") });
      continue;
    }
    if (!l.trim()) { i++; continue; }
    const h = l.match(/^(#{1,6})\s+(.*)/);
    if (h) { out.push({ kind: "h", level: h[1].length, text: h[2] }); i++; continue; }
    if (/^\s*([-*_])(\s*\1){2,}\s*$/.test(l)) { out.push({ kind: "hr" }); i++; continue; }
    if (l.trim().startsWith("|") && /^\s*\|?[\s:-]+\|[\s|:-]*$/.test(lines[i + 1] ?? "")) {
      const head = cells(l);
      const rows: string[][] = [];
      for (i += 2; i < lines.length && lines[i].trim().startsWith("|"); i++) rows.push(cells(lines[i]));
      out.push({ kind: "table", head, rows });
      continue;
    }
    const kind = LIST.ul.test(l) ? "ul" : LIST.ol.test(l) ? "ol" : null;
    if (kind) {
      const items: string[] = [];
      for (; i < lines.length && lines[i].trim(); i++) {
        if (LIST[kind].test(lines[i])) items.push(lines[i].replace(LIST[kind], ""));
        else if (LIST.ul.test(lines[i]) || LIST.ol.test(lines[i])) break;
        else items[items.length - 1] += " " + lines[i].trim();
      }
      out.push({ kind, items });
      continue;
    }
    const quote = l.startsWith(">");
    const para: string[] = [];
    for (; i < lines.length && lines[i].trim() && lines[i].startsWith(">") === quote
      && !/^(#{1,6}\s|\s*(`{3}|~{3}))/.test(lines[i]) && (quote || !(LIST.ul.test(lines[i]) || LIST.ol.test(lines[i]))); i++) {
      para.push(quote ? lines[i].replace(/^>\s?/, "") : lines[i]);
    }
    out.push({ kind: quote ? "quote" : "p", text: para.join("\n") });
  }
  return out;
}

export function inline(src: string): Inline[] {
  const out: Inline[] = [];
  const re = /`([^`]+)`|\*\*(.+?)\*\*|\[([^\]]+)\]\((https?:\/\/[^)\s]+)\)|\*([^*\s][^*]*?)\*/g;
  let last = 0;
  for (const m of src.matchAll(re)) {
    if (m.index > last) out.push({ t: "text", text: src.slice(last, m.index) });
    if (m[1] != null) out.push({ t: "code", text: m[1] });
    else if (m[2] != null) out.push({ t: "b", text: m[2] });
    else if (m[3] != null) out.push({ t: "a", text: m[3], href: m[4] });
    else out.push({ t: "i", text: m[5] });
    last = m.index + m[0].length;
  }
  if (last < src.length) out.push({ t: "text", text: src.slice(last) });
  return out;
}

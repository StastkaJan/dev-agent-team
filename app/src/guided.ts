// ADR 0039: the Guided review's snippets. Tier hunks (from tiers.rs, on the same diff as the
// app's) are split into parts by enclosing definition; parts are grouped into one snippet per
// file › definition and ordered by risk, never alphabetically by file.
import type { DiffFile, Hunk } from "./diff";

export interface TierPart { symbol: string; from: number; to: number; fp: string; reviewed?: boolean }
export interface Tier {
  id: string; file: string; new_start: number; tier: "must-read" | "skim" | "skip"; reasons: string[];
  rule?: string; rank?: number; test?: boolean; renamed_from?: string; parts?: TierPart[];
}
/// A slice `[from, to)` of UI hunk `files[fi].hunks[hi]`'s lines.
export interface Piece { fi: number; hi: number; from: number; to: number; id: string }
export interface Snippet {
  key: string; file: string; symbol: string; tier: "must-read" | "skim"; rank: number; reasons: string[]; test: boolean;
  pieces: Piece[];
  /// Why it is filtered out (a skip rule or "reviewed in an earlier pass"); undefined = to read.
  filtered?: string;
}
export interface Snippets { tests: Snippet[]; mustRead: Snippet[]; skim: Snippet[]; filtered: Snippet[] }

const NO_RANK = 6;
/// New-side start line from a hunk header, as tiers.rs keys hunks (`file:new_start`).
export const hunkStart = (h: Hunk) => +(/\+(\d+)/.exec(h.header)?.[1] ?? 0);
const context = (h: Hunk) => /@@[^@]*@@\s*(.*)$/.exec(h.header)?.[1].trim() || "(top level)";
/// Key of a piece; a hunk is opened when all its unreviewed pieces were shown.
export const pieceKey = (p: { id: string; from: number }) => `${p.id}#${p.from}`;

export function buildSnippets(files: DiffFile[], tiers: Tier[]): Snippets {
  const groups = new Map<string, Snippet>();
  const add = (file: string, symbol: string, t: Tier, piece: Piece | null, filtered?: string) => {
    const key = `${filtered ? "f" : "r"}|${file}|${symbol}`;
    let s = groups.get(key);
    if (!s) {
      s = { key, file, symbol, tier: "skim", rank: NO_RANK, reasons: [], test: !!t.test, pieces: [], filtered };
      groups.set(key, s);
    }
    if (t.tier === "must-read" && !filtered) s.tier = "must-read";
    s.rank = Math.min(s.rank, t.rank ?? NO_RANK);
    for (const r of t.reasons) if (!s.reasons.includes(r)) s.reasons.push(r);
    if (piece) s.pieces.push(piece);
  };
  files.forEach((f, fi) => f.hunks.forEach((h, hi) => {
    const id = `${f.path}:${hunkStart(h)}`;
    const t: Tier = tiers.find((x) => x.file === f.path && x.new_start === hunkStart(h))
      ?? { id, file: f.path, new_start: hunkStart(h), tier: "skim", reasons: [] };
    const parts = t.parts?.length ? t.parts : [{ symbol: context(h), from: 0, to: h.lines.length, fp: "" }];
    for (const p of parts) {
      const piece = { fi, hi, from: p.from, to: Math.min(p.to, h.lines.length), id: t.id };
      const why = t.tier === "skip" ? t.reasons[0] ?? "filtered" : p.reviewed ? "reviewed in an earlier pass" : undefined;
      add(f.path, p.symbol, t, piece, why);
    }
  }));
  // Pure renames have no hunk in the diff.
  for (const t of tiers.filter((t) => t.new_start === 0)) {
    if (t.tier === "skip") add(t.file, `renamed from ${t.renamed_from ?? "?"}`, t, null, t.reasons[0]);
    else add(t.file, `renamed from ${t.renamed_from ?? "?"}`, t, null);
  }
  const all = [...groups.values()];
  for (const s of all) s.pieces.sort((a, b) => a.hi - b.hi || a.from - b.from);
  const order = (list: Snippet[]) => {
    const score = (s: Snippet) => (s.tier === "must-read" ? 0 : 10) + s.rank;
    const fileBest = new Map<string, number>();
    for (const s of list) fileBest.set(s.file, Math.min(fileBest.get(s.file) ?? 99, score(s)));
    const line = (s: Snippet) => s.pieces[0] ? s.pieces[0].hi * 1e6 + s.pieces[0].from : -1;
    return list.sort((a, b) => score(a) - score(b) || fileBest.get(a.file)! - fileBest.get(b.file)!
      || (a.file < b.file ? -1 : a.file > b.file ? 1 : 0) || line(a) - line(b));
  };
  const toRead = all.filter((s) => !s.filtered);
  return {
    tests: order(toRead.filter((s) => s.test)),
    mustRead: order(toRead.filter((s) => !s.test && s.tier === "must-read")),
    skim: order(toRead.filter((s) => !s.test && s.tier === "skim")),
    filtered: all.filter((s) => s.filtered).sort((a, b) => a.filtered!.localeCompare(b.filtered!) || a.file.localeCompare(b.file)),
  };
}

/// Must-read hunk ids whose every unreviewed part has been shown (ADR 0018's `opened`).
export function openedIds(tiers: Tier[], shown: Set<string>): string[] {
  return tiers.filter((t) => t.tier === "must-read").filter((t) => {
    const parts = (t.parts ?? []).filter((p) => !p.reviewed);
    return parts.length ? parts.every((p) => shown.has(pieceKey({ id: t.id, from: p.from }))) : shown.has(pieceKey({ id: t.id, from: 0 }));
  }).map((t) => t.id);
}

/// "6 imports reordered, 5 moved, …": the filtered snippets counted by reason kind.
export function filteredSummary(filtered: Snippet[]): string {
  const kind = (why: string) => why.replace(/ \(.*$/, "").replace(/ (to|from) \S+$/, "").replace(/^renamed from .*/, "renamed");
  const counts = new Map<string, number>();
  for (const s of filtered) counts.set(kind(s.filtered!), (counts.get(kind(s.filtered!)) ?? 0) + 1);
  return [...counts].sort((a, b) => b[1] - a[1]).map(([k, n]) => `${n} ${k}`).join(", ");
}

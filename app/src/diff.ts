// Unified diff → files → hunks → lines with old/new line numbers.
export interface DiffLine {
  kind: "add" | "del" | "ctx";
  text: string;
  old: number | null;
  new: number | null;
}
export interface Hunk {
  header: string;
  lines: DiffLine[];
}
export interface DiffFile {
  path: string;
  adds: number;
  dels: number;
  hunks: Hunk[];
}

export function parseDiff(diff: string): DiffFile[] {
  const files: DiffFile[] = [];
  let file: DiffFile | null = null;
  let hunk: Hunk | null = null;
  let o = 0;
  let n = 0;
  for (const line of diff.split("\n")) {
    if (line.startsWith("diff --git ")) {
      const m = / b\/(.*)$/.exec(line);
      file = { path: m ? m[1] : line, adds: 0, dels: 0, hunks: [] };
      files.push(file);
      hunk = null;
    } else if (!file || line.startsWith("--- ") || line.startsWith("+++ ") || line.startsWith("index ")) {
      continue;
    } else if (line.startsWith("@@")) {
      const m = /@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@(.*)/.exec(line);
      o = m ? +m[1] : 0;
      n = m ? +m[2] : 0;
      hunk = { header: line, lines: [] };
      file.hunks.push(hunk);
    } else if (hunk && line.startsWith("+")) {
      hunk.lines.push({ kind: "add", text: line.slice(1), old: null, new: n++ });
      file.adds++;
    } else if (hunk && line.startsWith("-")) {
      hunk.lines.push({ kind: "del", text: line.slice(1), old: o++, new: null });
      file.dels++;
    } else if (hunk && line.startsWith(" ")) {
      hunk.lines.push({ kind: "ctx", text: line.slice(1), old: o++, new: n++ });
    }
  }
  return files;
}

export interface DiffMatch { file: number; hunk: number; line: number }

export function searchDiff(files: DiffFile[], query: string): DiffMatch[] {
  if (!query) return [];
  const needle = query.toLowerCase();
  const matches: DiffMatch[] = [];
  files.forEach((file, fi) => file.hunks.forEach((hunk, hi) => hunk.lines.forEach((line, li) => {
    if (line.text.toLowerCase().includes(needle)) matches.push({ file: fi, hunk: hi, line: li });
  })));
  return matches;
}

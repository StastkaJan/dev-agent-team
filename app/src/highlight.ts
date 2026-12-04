import hljs from "highlight.js/lib/common";
import dockerfile from "highlight.js/lib/languages/dockerfile";
import typescript from "highlight.js/lib/languages/typescript";
import type { DiffLine } from "./diff";

hljs.registerLanguage("dockerfile", dockerfile);
hljs.registerLanguage("tsx", (api) => {
  const language = typescript(api);
  language.aliases = ["jsx"];
  // shortcut: use TypeScript tokens for JSX fragments; a dedicated JSX grammar is needed for markup-specific colors.
  // XML embedding waits for closing tags outside the hunk and leaves the remaining code uncolored.
  language.contains = language.contains?.map((mode) => typeof mode !== "string" && mode.contains
    ? { ...mode, contains: mode.contains.filter((child) => typeof child === "string" || child.subLanguage !== "xml") }
    : mode);
  return language;
});
const aliases = new Map(Object.entries({ sh: "bash", zsh: "bash", yml: "yaml", md: "markdown", toml: "ini", txt: "plaintext", text: "plaintext" }));

export function codeLanguage(hint: string): string {
  if (hint.startsWith("dat-config:")) hint = hint.slice(11);
  if (hint.startsWith("dat-skill:")) return "markdown";
  const name = hint.toLowerCase().split(/[\\/]/).pop() ?? "";
  const ext = name.includes(".") ? name.split(".").pop()! : name;
  return aliases.get(ext) ?? ext;
}

export function highlightCode(text: string, hint = ""): string {
  const language = codeLanguage(hint);
  return language
    ? hljs.highlight(text, { language: hljs.getLanguage(language) ? language : "plaintext", ignoreIllegals: true }).value
    : hljs.highlightAuto(text).value;
}

// Balance generated spans so each diff row can render independently, even inside a multiline token.
function highlightedLines(text: string, hint: string): string[] {
  const spans: string[] = [];
  return highlightCode(text, hint).split("\n").map((line) => {
    const prefix = spans.join("");
    for (const [tag] of line.matchAll(/<span\b[^>]*>|<\/span>/g)) {
      if (tag === "</span>") spans.pop();
      else spans.push(tag);
    }
    return prefix + line + "</span>".repeat(spans.length);
  });
}

export function highlightDiff(lines: DiffLine[], path: string): string[] {
  const before = highlightedLines(lines.filter((l) => l.kind !== "add").map((l) => l.text).join("\n"), path);
  const after = highlightedLines(lines.filter((l) => l.kind !== "del").map((l) => l.text).join("\n"), path);
  let old = 0, next = 0;
  return lines.map((line) => {
    if (line.kind === "del") return before[old++];
    if (line.kind === "ctx") old++;
    return after[next++];
  });
}

// Worker, relay and daemon texts are untrusted: these helpers only split them, and callers render
// the parts as React text and `<code>` elements, never as HTML.

/** A reason split on backticks: commands become `code` parts, everything else stays text. */
export function codeSpans(reason: string): { text: string; code: boolean }[] {
  const parts = reason.split("`");
  // An even count of parts means an odd count of backticks: an unpaired one is no command.
  if (parts.length < 3 || parts.length % 2 === 0) return [{ text: reason, code: false }];
  return parts.map((text, i) => ({ text, code: i % 2 === 1 })).filter((p) => p.text !== "");
}

/** "via relay (3 min ago)" from `worker_link` and now (unix seconds); "" without a link. */
export function viaText(link: { via?: string; at?: number } | null | undefined, now: number): string {
  if (!link?.via) return "";
  if (typeof link.at !== "number") return `via ${link.via}`;
  const s = Math.max(0, now - link.at);
  const age = s < 60 ? "just now"
    : s < 5400 ? `${Math.round(s / 60)} min ago`
    : s < 129600 ? `${Math.round(s / 3600)} h ago`
    : `${Math.round(s / 86400)} d ago`;
  return `via ${link.via} (${age})`;
}

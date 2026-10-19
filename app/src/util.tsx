import { useState } from "react";
import { invoke } from "@tauri-apps/api/core";

export const ago = (ts: number) => {
  const s = Math.max(0, Date.now() / 1000 - ts);
  if (s < 90) return `${Math.round(s)}s ago`;
  if (s < 5400) return `${Math.round(s / 60)}m ago`;
  if (s < 129600) return `${Math.round(s / 3600)}h ago`;
  return `${Math.round(s / 86400)}d ago`;
};

export const until = (ts: number) => {
  const s = ts - Date.now() / 1000;
  if (s <= 0) return "now";
  const d = Math.floor(s / 86400), h = Math.floor((s % 86400) / 3600), m = Math.floor((s % 3600) / 60);
  return d > 0 ? `${d}d ${h}h` : h > 0 ? `${h}h ${m}m` : `${m}m`;
};

/// 950 → "950", 12345 → "12.3k", 4200000 → "4.2M"
export const num = (n: number) =>
  n >= 1e6 ? `${(n / 1e6).toFixed(1)}M` : n >= 1e3 ? `${(n / 1e3).toFixed(1)}k` : `${n}`;

export const time = (ts: number) => new Date(ts * 1000).toLocaleString();

/// Opens in the browser; sandbox `local://` PRs open their generated review page.
export function Link({ url, label }: { url?: string | null; label?: string }) {
  const [error, setError] = useState<string | null>(null);
  if (!url) return null;
  return (
    <>
      <a href="#" onClick={(e) => { e.preventDefault(); invoke("open_url", { url }).catch((err) => setError(String(err))); }}>
        {label ?? url}
      </a>
      {error && <span className="error"> {error}</span>}
    </>
  );
}

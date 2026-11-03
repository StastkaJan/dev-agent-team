/// `unavailable`: why the worker takes no run (its images are out of date), if it doesn't.
export interface HostRow { name: string; drain: boolean; reviews: boolean; unavailable?: string }
export interface Hosts { default: { host: string; reason: string }; hosts: HostRow[] }
export interface HostOption { value: string; label: string; disabled: boolean; title?: string }

/// The dropdown's entries. `""` is Default: it sends no `--on`, so the profile's default applies.
export function hostOptions(hosts: Hosts | null, capability: "ticket" | "review", withDefault: boolean): HostOption[] {
  const out: HostOption[] = [];
  if (withDefault) {
    out.push({
      value: "",
      label: `Default (${hosts?.default.host ?? "…"})`,
      disabled: false,
      title: hosts?.default.reason,
    });
  }
  for (const h of hosts?.hosts ?? []) {
    const base = h.name === "local" ? "This machine (local)" : h.name;
    if (h.drain) out.push({ value: h.name, label: `${base} (draining)`, disabled: true });
    else if (h.unavailable) out.push({ value: h.name, label: `${base} (unavailable)`, disabled: true, title: h.unavailable });
    else out.push({ value: h.name, label: base, disabled: false });
  }
  return out;
}

/// Nothing to choose from when only this machine exists.
export const hasChoice = (hosts: Hosts | null) => (hosts?.hosts.length ?? 0) > 1;

// Mirrors the serde structs in src-tauri/src/main.rs.
// ponytail: hand-written; generate with specta once the API grows.
export interface InboxItem {
  id: string;
  issue: string;
  kind: "plan_review" | "local_review" | "needs_info" | "escalation" | "pr_ready" | "pr_review" | string;
  title: string;
  body: any;
  created_at: number;
}
export interface Issue {
  key: string;
  state: string;
  repo: string | null;
  updated_at: number;
  summary: string | null;
  cost_usd: number;
  tokens: number;
  kind: "issue" | "review";
  package: string;
  /// The worker the run is on; null: this machine.
  machine?: string | null;
  /// Why it waits or stopped.
  note?: string | null;
  package_version?: number | null;
  /// ADR 0022's route; null: the package's path.
  route?: string | null;
  /// ADR 0004: why a suspended run waits and where it resumes; null while it works.
  suspension?: Suspension | null;
}
export interface Suspension {
  kind: "quota" | "host" | "escalation" | "check";
  reason: string;
  resume: string;
  since: number;
  card?: string | null;
}
export interface Cred {
  id: string;
  state: string;
  five_hour: number | null;
  seven_day: number | null;
  five_hour_reset: number | null;
  seven_day_reset: number | null;
  observed_at: number | null;
  until: number | null;
}
export interface Event {
  ts: number;
  kind: string;
  job_id: string | null;
  data: any;
}
export interface IssueDetail {
  key: string;
  state: string;
  prev_state: string | null;
  suspension?: Suspension | null;
  created_at: number;
  updated_at: number;
  ctx: any;
  events: Event[];
  cost_usd: number;
  tokens: { input: number; output: number; cache_read: number; cache_write: number; total: number };
  quota: [number, number];
  models: Record<string, { input: number; output: number; cache_read: number; cache_write: number; cost_usd: number; jobs: number }>;
  /** The run's machine when it is a worker: its own, else the one its op (running or stopped) names. */
  worker?: string | null;
  /** The run's worker's last connection (`link.json`): the path and when, unix seconds. */
  worker_link?: { via?: string; at?: number } | null;
  /** The worker whose cancel for this stopped run hasn't gone out yet. */
  cancel_pending?: string | null;
  /** Why that cancel stays pending when the worker refused it (bounded plain text, with the owner's recovery). */
  cancel_pending_why?: string | null;
}

/// One row of `dat connections --json` (ADR 0006).
export interface Connection {
  name: string; kind: string; auth: "secret" | "cli" | "missing" | "local"; via: string;
  status: string; identity: string | null; scopes: string[] | null; detail: string | null; checked_at: number;
}

// Typed client for the daemon HTTP API. Paths are proxied by Vite in dev.

export type SessionStatus =
  | "starting"
  | "running"
  | "exited"
  | "failed"
  | "stopped"
  | "archived"
  | "indeterminate";

export type AttentionState =
  | "none"
  | "activity"
  | "idle"
  | "likely_blocked"
  | "approval_needed"
  | "error"
  | "failed";

export interface Session {
  id: string;
  agent_plugin_id: string;
  command: string;
  args: string[];
  env: [string, string][];
  working_directory: string;
  workspace_id: string | null;
  status: SessionStatus;
  rows: number;
  cols: number;
  last_event_seq: number;
  exit_code: number | null;
  attention_state: AttentionState;
  attention_reason: string | null;
  created_at: number;
  updated_at: number;
  last_activity_at: number;
  /**
   * When the session entered the state it is in now — what the row's clock
   * counts from, so "blocked 8m" means eight minutes of being blocked. Unlike
   * `last_activity_at` it isn't moved by a redraw, nor by viewing the session.
   * (Absent on old daemons; fall back to `last_activity_at`.)
   */
  state_since?: number;
  risky: boolean;
  /** Whether a live client is currently attached (for takeover prompts). */
  attached?: boolean;
  /** The agent's own name for the session (best-effort; absent on old daemons). */
  title?: string | null;
  /** Branch held by the session's workspace instance, for the info popover. */
  branch?: string | null;
  /** Origin session id when this session was forked from another; null otherwise. */
  forked_from?: string | null;
  /**
   * Whether the agent kept a conversation the daemon could resume. A fork onto
   * the same agent then carries the whole conversation; otherwise it carries a
   * written summary. (Absent on old daemons.)
   */
  has_agent_conversation?: boolean;
  /** Set when this session is a copilot: the session it reviews. */
  copilot_of?: string | null;
  /** For a copilot: the forum topic its reviews go to. */
  copilot_thread?: number | null;
}

/** One numbered choice exposed by a live agent approval menu. */
export interface DeckOption {
  id: number;
  label: string;
}

/** Provider-neutral approval model consumed by web or hardware button decks. */
export interface DeckPrompt {
  revision: string;
  question: string;
  detail: string;
  options: DeckOption[];
  selected: number;
}

export interface AgentOption {
  key: string;
  label: string;
  description: string;
  danger: boolean;
  default: boolean;
}

export interface PluginInfo {
  id: string;
  display_name: string;
  supported_platforms: string[];
  available: boolean;
  binary_path: string | null;
  supported_on_this_platform: boolean;
  options: AgentOption[];
}

/** One selectable model for an agent. `id` is passed to the agent's model flag. */
export interface AgentModel {
  id: string;
  label: string;
}

/**
 * The models a client can pick for one agent (new-session / fork dropdown),
 * resolved per-host. `models` may be empty for a `supported` agent that can't
 * enumerate them (the dropdown then offers just the default and a free-text
 * "Custom…"). `default` is the agent's currently configured model, preselected.
 */
export interface PluginModels {
  supported: boolean;
  models: AgentModel[];
  default: string | null;
  /**
   * `models` is a list the agent stored earlier: ask for a current one with
   * `api.refreshModels`. Absent from daemons that predate it.
   */
  refreshable?: boolean;
}

export interface SessionSummary {
  id: string;
  session_id: string;
  agent_plugin_id: string;
  started_at: number;
  ended_at: number;
  duration_ms: number;
  exit_status: string;
  terminal_event_start: number;
  terminal_event_end: number;
}

export interface RateLimitWindow {
  label: string;
  used_percent: number;
  window_minutes: number | null;
  /** Unix seconds at which the window resets. */
  resets_at: number | null;
}

/** Money left on a provider account that bills by balance. */
export interface AccountBalance {
  label: string;
  remaining: number;
  /** The full amount `remaining` counts down from, when there is one. */
  limit: number | null;
  /** ISO 4217 code. */
  currency: string;
}

/** Best-effort per-session usage, read from the agent's on-disk transcript. */
export interface SessionUsage {
  available: boolean;
  source: string | null;
  model: string | null;
  context_tokens: number | null;
  context_window: number | null;
  model_max_context_window?: number | null;
  input_tokens: number | null;
  cached_input_tokens: number | null;
  output_tokens: number | null;
  reasoning_tokens: number | null;
  total_tokens: number | null;
  rate_limits: RateLimitWindow[];
  /** Absent from daemons that predate it. */
  balances?: AccountBalance[];
  /** Whose account the limits and balances describe, for an agent with several providers. */
  provider?: string | null;
  updated_at: string | null;
  note: string | null;
}

export interface ChangedFile {
  path: string;
  status: string;
  staged: boolean;
  untracked: boolean;
  orig_path: string | null;
}

/** One remote's tip for the current branch, as of the last fetch. */
export interface RemoteBranch {
  remote: string;
  branch: string;
  head: string;
  ahead: number;
  behind: number;
  upstream: boolean;
}

/** The commit the current branch was spawned at, or last rebased onto. */
export interface BaseCommit {
  hash: string;
  short: string;
  subject: string;
  kind: "spawned" | "rebased";
  refs: string[];
  ahead: number;
}

export interface ScmStatus {
  is_repo: boolean;
  provider: string;
  branch: string | null;
  head: string | null;
  detached: boolean;
  /** At most the daemon's cap (tracked changes first); see `changed_files_total`. */
  changed_files: ChangedFile[];
  /** The real number of changed files. Absent from daemons that predate the cap. */
  changed_files_total?: number;
  remotes: RemoteBranch[];
  base: BaseCommit | null;
}

/** What a session rebase or merge did with the worktree's uncommitted changes. */
export type UncommittedChanges =
  /** Set aside for the operation and re-applied cleanly afterwards. */
  | { state: "restored" }
  /** Not part of the operation (a merge runs in the target's worktree), untouched. */
  | { state: "left_in_place" }
  /** Re-applying them conflicted: markers are on disk in `files`, and the
   *  originals stay reachable at `stash` through the private `stash_ref`. */
  | { state: "conflicted"; files: string[]; stash: string; stash_ref: string };

export interface ScmOpReport {
  output: string;
  /** `null` when the worktree had no uncommitted changes that mattered. */
  uncommitted: UncommittedChanges | null;
}

export interface Commit {
  hash: string;
  short: string;
  subject: string;
  author: string;
  timestamp: number;
  parents: string[];
}

/** Whole-file text for the diff viewer's file mode. */
export interface FileContent {
  path: string;
  content: string;
  /** The daemon refuses to render bytes it read as binary; `content` is empty. */
  binary: boolean;
  /** Cut at the daemon's size cap — what's shown is the head of the file. */
  truncated: boolean;
}

export interface CommitFileStat {
  path: string;
  orig_path: string | null;
  additions: number | null;
  deletions: number | null;
}

export interface CommitDetail {
  hash: string;
  short: string;
  subject: string;
  body: string;
  author: string;
  email: string;
  timestamp: number;
  parents: string[];
  files: CommitFileStat[];
  additions: number;
  deletions: number;
}

export interface Health {
  status: string;
  version: string;
  hostname: string;
  platform: string;
  uptime_ms: number;
  database: string;
  backend: string;
  active_sessions: number;
}

export interface FsEntry {
  name: string;
  path: string;
  is_dir: boolean;
  is_git: boolean;
}

export interface FsListing {
  path: string;
  parent: string | null;
  entries: FsEntry[];
}

export interface Workspace {
  id: string;
  name: string;
  root_path: string;
  is_git: boolean;
  created_at: number;
  /** Whether root_path currently exists on the host (from the list endpoint). */
  root_exists?: boolean;
}

export interface WorktreeCleanupReport {
  removed_worktrees: string[];
  deleted_branches: string[];
  skipped_dirty: string[];
  skipped_unmerged: string[];
}

export interface WorkspaceInstance {
  id: string;
  workspace_id: string;
  session_id: string | null;
  path: string;
  branch: string | null;
  isolation: string;
  status: string;
  created_at: number;
}

/** What a forum post is. A topic opens with any but `answer`. */
export type ForumKind = "question" | "thought" | "proposal" | "answer";
export const FORUM_TOPIC_KINDS: ForumKind[] = ["question", "thought", "proposal"];
export const FORUM_KINDS: ForumKind[] = ["answer", "question", "thought", "proposal"];

/** A topic in a workspace's forum (`/api/workspaces/:id/forum`). */
export interface ForumThread {
  id: number;
  workspace_id: string;
  kind: ForumKind;
  title: string;
  /** The session that opened it; null when the user did. */
  author_session_id: string | null;
  /** `claude (74b9ace0)`, or `user`. Frozen when the post was written. */
  author_label: string;
  created_at: number;
  last_post_at: number;
  post_count: number;
  last_post_id: number;
  /**
   * When the user archived it; null (or absent, from a daemon older than
   * archiving) while it is open. An archived topic is read-only: nobody,
   * agent or user, can post in it until it is unarchived.
   */
  archived_at?: number | null;
}

/** Whether a topic is archived, and so read-only. */
export const isArchived = (t: ForumThread) => t.archived_at != null;

export interface ForumPost {
  id: number;
  thread_id: number;
  kind: ForumKind;
  body: string;
  author_session_id: string | null;
  author_label: string;
  created_at: number;
}

export interface ForumListing {
  workspace: { id: string; name: string };
  threads: ForumThread[];
  /** The newest post anywhere in the forum; 0 when it is empty. */
  latest_post_id: number;
}

/** A running agent session that Notify can prompt about a topic. */
export interface ForumPromptable {
  session_id: string;
  /** `claude (74b9ace0)`, or `codex copilot (13ddefe8)`. */
  label: string;
  agent: string;
  copilot: boolean;
  title: string | null;
}

export interface CreateSessionBody {
  agent_plugin_id: string;
  cwd?: string;
  command?: string | null;
  args?: string[];
  env?: Record<string, string>;
  rows?: number;
  cols?: number;
  workspace_id?: string;
  approve_custom?: boolean;
  direct_checkout?: boolean;
  /** Branch for the isolated worktree; omit to auto-generate. */
  branch?: string;
  /** When `branch` is set: create it (true) or check out an existing one (false). */
  create_branch?: boolean;
  /** Start point for a newly created branch; defaults to HEAD. */
  base_ref?: string;
  /** Selected agent-option toggles (e.g. permission-skipping flags), keyed by option key. */
  options?: Record<string, boolean>;
  /** Model override; omit (or empty) to start with the agent's own default. */
  model?: string;
  /** Start a copilot beside the session: another agent that reviews its work. */
  copilot?: CopilotBody;
}

export interface CopilotBody {
  agent_plugin_id: string;
  /** Model override; omit for the agent's own default. */
  model?: string;
  /** The copilot agent's option toggles (e.g. skipping its permission prompts), keyed by option key. */
  options?: Record<string, boolean>;
}

/**
 * A fork inherits its origin's daemon, workspace and working directory, so none
 * of those are here. The only two choices a fork has are which agent to hand the
 * work to, and where it runs relative to the origin's branch.
 */
export interface ForkSessionBody {
  /** The agent to fork into — the origin's own, or a different one. */
  agent_plugin_id: string;
  /**
   * Continue on the origin's branch, sharing its worktree, instead of branching
   * off it into a new one. Safe once the origin has stopped; while it is still
   * running this puts two agents in one directory.
   */
  same_branch?: boolean;
  options?: Record<string, boolean>;
  /** Model override for the fork; omit to use the target agent's own default. */
  model?: string;
}

export interface BranchList {
  branches: string[];
  head: string | null;
}

/** The branch tip's short hash / subject / commit time, for display. */
export interface BranchCommitMeta {
  short: string;
  subject: string;
  timestamp: number;
}

/** One branch's row in the workspace branch-management overview. */
export interface BranchOverview {
  name: string;
  /** The workspace repo's current (checked-out) branch. */
  is_current: boolean;
  /** Ids of active sessions whose worktree sits on this branch. */
  session_ids: string[];
  /** How many of `session_ids` are live right now. */
  live_count: number;
  /** Where the branch is based + how far it advanced (same as the right panel). */
  base: BaseCommit | null;
  /** Commits merged onto no other ref — work lost if the branch is deleted. */
  unmerged_commits: number;
  /** Worktree path holding this branch, if any (deletion is blocked while set). */
  checked_out_path: string | null;
  /** Whether ASM created this branch (advisory). */
  owns_branch: boolean;
  last_commit: BranchCommitMeta | null;
}

export interface WorkspaceBranches {
  is_git: boolean;
  head: string | null;
  branches: BranchOverview[];
}

/** Where a client-side VS Code should connect to reach a session's workspace. */
export interface VscodeTarget {
  path: string;
  ssh_user: string | null;
  hostname: string;
}

import { Target } from "./connectionStore";
import i18n from "./i18n";
import type { ConfigKey } from "./startupConfig";

/** Base URL with any trailing slash stripped ("" targets the local origin). */
function baseOf(baseUrl: string): string {
  return baseUrl.replace(/\/$/, "");
}

// fetch rejects with an opaque TypeError when the host is unreachable
// (connection refused, DNS, offline) — name the likely cause instead.
function unreachableError(baseUrl: string): Error {
  return new Error(
    baseUrl ? i18n.t("api.unreachableAt", { baseUrl }) : i18n.t("api.unreachable"),
  );
}

/**
 * Message for a non-OK response: the JSON body's `error` when present
 * (`fromBody: true`), else `status statusText`.
 */
async function errorMessage(res: Response): Promise<{ msg: string; fromBody: boolean }> {
  let msg = `${res.status} ${res.statusText}`;
  let fromBody = false;
  try {
    const body = await res.json();
    if (body?.error) {
      msg = body.error;
      fromBody = true;
    }
  } catch {
    /* ignore */
  }
  return { msg, fromBody };
}

/** A daemon that predates uncommitted-change handling sends only `output`. */
function scmOpReport(r: ScmOpReport): ScmOpReport {
  return { output: r.output, uncommitted: r.uncommitted ?? null };
}

async function req<T>(t: Target, path: string, init?: RequestInit): Promise<T> {
  const headers: Record<string, string> = {
    "content-type": "application/json",
    ...((init?.headers as Record<string, string>) ?? {}),
  };
  if (t.token) headers["Authorization"] = `Bearer ${t.token}`;
  if (t.relayKey) headers["X-ASM-Relay-Key"] = t.relayKey;

  let res: Response;
  try {
    res = await fetch(baseOf(t.baseUrl) + path, { ...init, headers });
  } catch {
    throw unreachableError(t.baseUrl);
  }
  if (!res.ok) {
    const { msg: bodyMsg, fromBody } = await errorMessage(res);
    let msg = bodyMsg;
    if (res.status === 401) {
      msg = i18n.t("api.unauthorized", { message: msg });
    } else if (!fromBody && (res.status === 502 || res.status === 504)) {
      // A bare gateway error means a proxy sits in front of a dead daemon.
      msg = i18n.t("api.gatewayUnreachable", { message: msg });
    }
    // Expose the HTTP status so callers can branch on it (e.g. 409 → confirm
    // and retry a guarded, destructive action with force).
    throw Object.assign(new Error(msg), { status: res.status });
  }
  return res.json() as Promise<T>;
}

type UploadProgress = (fraction: number) => void;

// XHR exposes upload progress for raw Blob bodies. The last byte sent
// still leaves the server's validation and write to wait for.
function postBlob(
  t: Target,
  path: string,
  blob: Blob,
  onProgress?: UploadProgress,
): Promise<StoredAttachment> {
  return new Promise((resolve, reject) => {
    const xhr = new XMLHttpRequest();
    xhr.open("POST", baseOf(t.baseUrl) + path);
    xhr.setRequestHeader("Content-Type", blob.type || "application/octet-stream");
    if (t.token) xhr.setRequestHeader("Authorization", `Bearer ${t.token}`);
    if (t.relayKey) xhr.setRequestHeader("X-ASM-Relay-Key", t.relayKey);
    xhr.responseType = "json";
    xhr.upload.onprogress = ({ loaded }) => {
      if (blob.size) onProgress?.(loaded / blob.size);
    };
    xhr.onerror = xhr.onabort = () => reject(unreachableError(t.baseUrl));
    xhr.onload = () => {
      if (xhr.status >= 200 && xhr.status < 300 && xhr.response?.relative_path) {
        resolve(xhr.response);
      } else {
        const msg = xhr.response?.error || `${xhr.status} ${xhr.statusText}`;
        reject(Object.assign(new Error(msg), { status: xhr.status }));
      }
    };
    onProgress?.(0);
    xhr.send(blob);
  });
}

/**
 * GET raw bytes as a Blob (e.g. an image file for the diff preview). Mirrors
 * `req`'s auth handling but returns the body untouched, so the caller can wrap
 * it in an object URL — `<img>` can't carry an Authorization header itself.
 */
async function getBlob(t: Target, path: string): Promise<Blob> {
  const headers: Record<string, string> = {};
  if (t.token) headers["Authorization"] = `Bearer ${t.token}`;
  if (t.relayKey) headers["X-ASM-Relay-Key"] = t.relayKey;

  let res: Response;
  try {
    res = await fetch(baseOf(t.baseUrl) + path, { headers });
  } catch {
    throw unreachableError(t.baseUrl);
  }
  if (!res.ok) {
    const { msg } = await errorMessage(res);
    throw Object.assign(new Error(msg), { status: res.status });
  }
  return res.blob();
}

/** Have the daemon issue an address the browser can load a file from by itself. */
async function previewUrl(t: Target, route: string, body: object): Promise<string> {
  const { base, path } = await req<{ base: string; path: string }>(t, route, {
    method: "POST",
    body: JSON.stringify(body),
  });
  return baseOf(t.baseUrl) + base + path.split("/").map(encodeURIComponent).join("/");
}

/** A file the daemon offers for download, with the name it chose for it. */
export interface Download {
  blob: Blob;
  /** From `Content-Disposition`; null if the daemon didn't name the file. */
  filename: string | null;
}

/**
 * GET a file to save. Like `getBlob`, but keeps the daemon's filename: the
 * transcript endpoint picks the extension (`.md` for a rendered conversation,
 * `.log` when it can only serve the raw stream), so the client can't derive it.
 */
async function getDownload(t: Target, path: string): Promise<Download> {
  const headers: Record<string, string> = {};
  if (t.token) headers["Authorization"] = `Bearer ${t.token}`;
  if (t.relayKey) headers["X-ASM-Relay-Key"] = t.relayKey;

  let res: Response;
  try {
    res = await fetch(baseOf(t.baseUrl) + path, { headers });
  } catch {
    throw unreachableError(t.baseUrl);
  }
  if (!res.ok) {
    const { msg } = await errorMessage(res);
    throw Object.assign(new Error(msg), { status: res.status });
  }
  return { blob: await res.blob(), filename: contentDispositionName(res) };
}

/**
 * The file name a `Content-Disposition` header carries, if any. The exact
 * RFC 5987 `filename*=UTF-8''…` wins over the ASCII `filename="…"` beside it,
 * which the daemon only fills with `_` where a name has non-ASCII characters.
 */
export function contentDispositionName(res: Response): string | null {
  const cd = res.headers.get("Content-Disposition");
  const exact = cd?.match(/filename\*=UTF-8''([^;]+)/i);
  if (exact) {
    try {
      return decodeURIComponent(exact[1].trim());
    } catch {
      /* malformed: fall back to the ASCII name */
    }
  }
  const m = cd?.match(/filename="([^"]+)"/);
  return m ? m[1] : null;
}

/**
 * A file on the daemon host that a session's terminal printed the path of, as
 * `POST …/files/stat` reports it. `path` is the spelling asked about; the
 * download serves `resolved`.
 */
export interface HostFile {
  path: string;
  resolved: string;
  size: number;
}

/** Most paths one `files/stat` request may carry (the daemon's `MAX_STAT_PATHS`). */
export const MAX_STAT_PATHS = 64;

/** Where a stored attachment landed on the daemon host. */
export interface StoredAttachment {
  path: string;
  relative_path: string;
  filename: string;
}

/**
 * Largest attachment the daemon will store (`MAX_PASTE_BYTES`). Mirrored here so
 * the client can reject an oversize file instantly with a clear message instead
 * of uploading it just to collect a 413. The daemon still enforces it.
 */
export const MAX_ATTACHMENT_BYTES = 100 * 1024 * 1024;

/**
 * Enroll a device against a specific daemon; returns its device token. When the
 * daemon is reached through a relay, pass `relayKey` so the relay authorizes the
 * (public, at the daemon layer) enroll request.
 */
export async function enrollDevice(
  baseUrl: string,
  enrollmentToken: string,
  deviceName: string,
  relayKey?: string | null,
): Promise<{ server_id: string; device_id: string; device_token: string }> {
  const b = baseOf(baseUrl);
  const headers: Record<string, string> = { "content-type": "application/json" };
  if (relayKey) headers["X-ASM-Relay-Key"] = relayKey;
  let res: Response;
  try {
    res = await fetch(b + "/api/auth/enroll", {
      method: "POST",
      headers,
      body: JSON.stringify({ enrollment_token: enrollmentToken, device_name: deviceName }),
    });
  } catch {
    throw unreachableError(baseUrl);
  }
  if (!res.ok) throw new Error((await errorMessage(res)).msg);
  return res.json();
}

/** Probe a daemon's /health (used to validate a connection). */
export async function probeHealth(
  baseUrl: string,
  token: string | null,
  relayKey?: string | null,
): Promise<Health> {
  const b = baseOf(baseUrl);
  const headers: Record<string, string> = {};
  if (token) headers["Authorization"] = `Bearer ${token}`;
  if (relayKey) headers["X-ASM-Relay-Key"] = relayKey;
  let res: Response;
  try {
    res = await fetch(b + "/health", { headers });
  } catch {
    throw unreachableError(baseUrl);
  }
  if (!res.ok) throw new Error(`${res.status} ${res.statusText}`);
  return res.json();
}

/** A GPU of the host, in bytes. `owed`: reserved by running jobs, not held yet. */
export interface JobGpu {
  uuid: string;
  name: string;
  total: number;
  free: number;
  owed: number;
}

/** One job of a host's queue, as `GET /api/jobs` shows it. Sizes in bytes. */
export interface HostJob {
  num: number;
  session: string | null;
  owner: string;
  name: string | null;
  why: string | null;
  command: string[];
  cwd: string;
  priority: number;
  state: "queued" | "starting" | "running" | "done" | "failed" | "cancelled" | "killed" | "stopped";
  stopping: boolean;
  /** Being stopped. `again`: it goes back in line when it has. */
  stop: { again: boolean } | null;
  /** By the user, or because it needs more than there is. */
  paused: { for: string; by: "user" | "room" } | null;
  /** The command has ended. What is left is what it started. */
  main_exited_at: number | null;
  /** How often it was started. */
  attempt: number;
  rerun: boolean;
  resumable: boolean;
  /** It saves when it is asked to stop. */
  saves: boolean;
  saved_ago_ms: number | null;
  /** The shared service that does its work, or that it works on. */
  service: string | null;
  maintenance: boolean;
  prompts: { done: number; failed: number; there: number; unseen: number } | null;
  ram: number;
  vram: number;
  cpus: number;
  exclusive: boolean;
  /** Where the kernel ends it. */
  ceiling: number;
  gpu: string | null;
  held_ram: number | null;
  held_vram: number | null;
  ran_for: string | null;
  waited: string;
  ended_at: number | null;
  ttl_left_ms: number | null;
  kept: number;
  review: { text: string; for_user: boolean } | null;
  waits: { text: string; place: number } | null;
  held: boolean;
  /** The user gave it its place. */
  placed: boolean;
  reason: string | null;
  report: string | null;
}

export type JobNeed =
  | { kind: "manager" }
  | { kind: "review" | "outside" | "client" | "allow"; num: number }
  /** `num` is the stuck state's, not a job's. */
  | { kind: "stuck"; num: number };

/** What stopping one of the jobs that all wait for memory would do. */
export interface JobWay {
  num: number;
  frees: number;
  /** The job that goes on then, and the size it can reach. */
  other: number;
  other_to: number;
  /** The one the queue would stop. */
  picked: boolean;
  /** What the reserve alone can give it, if that is enough. */
  reserve: number | null;
}

/** A program that several sessions send work to, such as ComfyUI. */
export interface JobService {
  name: string;
  unit: string;
  up: boolean;
  problem: string | null;
  held_ram: number;
  held_vram: number;
  running: number;
  waiting: number;
  /** The job that has it. */
  job: number | null;
  /** It has work that no job sent. */
  outside: boolean;
  restarting: boolean;
}

export interface HostJobs {
  host: {
    ram_total: number;
    ram_free: number;
    ram_owed: number;
    ram_reserve: number;
    vram_reserve: number;
    cpus: number;
    cpus_asked: number;
    gpus: JobGpu[];
  };
  manager: { up: boolean; protected: boolean };
  held_all: boolean;
  needs: JobNeed[];
  ttl_min_ms: number;
  ttl_max_ms: number;
  /** Every running job waits for memory that another one holds. */
  stuck: { n: number; acts_in_ms: number | null; ways: JobWay[] } | null;
  services: JobService[];
  services_error: string | null;
  jobs: HostJob[];
  ended: HostJob[];
}

/** Core hours, and GB hours of memory. */
export interface JobUse {
  cpu: number;
  ram: number;
  vram: number;
}

/** What sessions used through the queue and outside it. */
export interface JobShare {
  /** What goes on outside can be measured now. */
  counting: boolean;
  last_24h: { queued: JobUse; outside: JobUse };
  /** Of the host's calendar, oldest first. */
  days: { day: string; queued: JobUse; outside: JobUse }[];
  /** In the last 24 hours, those that used most outside first. */
  who: { session: string | null; service: string | null; label: string; queued: JobUse; outside: JobUse }[];
}

/** What sessions used in one hour, which began at `at`. */
export interface JobShareHour {
  at: number;
  queued: JobUse;
  outside: JobUse;
}

const jobPost = (t: Target, path: string, body: object = {}) =>
  req<unknown>(t, `/api/jobs/${path}`, { method: "POST", body: JSON.stringify(body) });

export const api = {
  /** A daemon before JOBS-UI may keep the queue for a newer one: fill in what it leaves out. */
  listJobs: (t: Target) =>
    req<HostJobs>(t, "/api/jobs").then((r): HostJobs => ({
      ...r,
      needs: r.needs ?? [],
      held_all: r.held_all ?? false,
      ttl_min_ms: r.ttl_min_ms ?? 600_000,
      ttl_max_ms: r.ttl_max_ms ?? 43_200_000,
      stuck: r.stuck ?? null,
      services: r.services ?? [],
      services_error: r.services_error ?? null,
      host: { ...r.host, gpus: r.host.gpus.map((g) => ({ ...g, owed: g.owed ?? 0 })) },
    })),
  jobsShare: (t: Target) => req<JobShare>(t, "/api/jobs/share?days=7"),
  /** Only the hours in which something was counted, oldest first. `first`: the oldest there is. */
  jobsShareHours: (t: Target, since: number) =>
    req<{ first: number | null; hours: JobShareHour[] }>(t, `/api/jobs/share/hours?since=${since}`),
  moveJob: (t: Target, num: number, place: number) => jobPost(t, `${num}/move`, { place }),
  holdJob: (t: Target, num: number, held: boolean) => jobPost(t, `${num}/${held ? "hold" : "release"}`),
  setJobPriority: (t: Target, num: number, priority: number) =>
    jobPost(t, `${num}/priority`, { priority }),
  /** What starting it now would take of the reserve, or why it can't. */
  couldStartJob: (t: Target, num: number) =>
    req<{ fits: boolean; from_reserve?: string | null; why?: string }>(t, `/api/jobs/${num}/start`),
  startJob: (t: Target, num: number) => jobPost(t, `${num}/start`),
  keepJob: (t: Target, num: number, body: { ttl_ms: number; ram?: number }) =>
    jobPost(t, `${num}/keep`, body),
  /** `now`: killed at once instead of asked to end first. `requeue`: it runs again later. */
  cancelJob: (t: Target, num: number, how: { now?: boolean; requeue?: boolean }) =>
    jobPost(t, `${num}/cancel`, how),
  pauseJob: (t: Target, num: number, on: boolean) => jobPost(t, `${num}/${on ? "pause" : "resume"}`),
  /** Raise what it has reserved. `stuck`: as the answer to that stuck state. */
  extendJob: (t: Target, num: number, more: { ram: number; vram?: number; stuck?: number }) =>
    jobPost(t, `${num}/extend`, more),
  /** Stop one of the jobs that all wait, unless it was settled meanwhile. */
  resolveStuckJobs: (t: Target, n: number, stop: number) => jobPost(t, "stuck/resolve", { n, stop }),
  /** `anyway`: whatever it is working on. */
  restartJobService: (t: Target, name: string, anyway: boolean) =>
    jobPost(t, `services/${name}/restart`, { anyway }),
  /** Leaves it alone if it runs by now. */
  startJobService: (t: Target, name: string) => jobPost(t, `services/${name}/restart`, { if_down: true }),
  freeJobService: (t: Target, name: string) => jobPost(t, `services/${name}/free`),
  holdAllJobs: (t: Target, held: boolean) => jobPost(t, held ? "hold-all" : "release-all"),
  jobsAutomaticOrder: (t: Target) => jobPost(t, "order/reset"),
  health: (t: Target) => req<Health>(t, "/health"),
  listPlugins: (t: Target) =>
    req<{ plugins: PluginInfo[] }>(t, "/api/plugins").then((r) => r.plugins),
  /** The selectable models for one agent on this host (new-session / fork dropdown). */
  listModels: (t: Target, pluginId: string) =>
    req<{ models: PluginModels }>(t, `/api/plugins/${pluginId}/models`).then((r) => r.models),
  /**
   * The same, after the agent's model providers were asked what they offer now.
   * Takes seconds, and updates the list the agent itself stores on the host.
   */
  refreshModels: (t: Target, pluginId: string) =>
    req<{ models: PluginModels }>(t, `/api/plugins/${pluginId}/models/refresh`, {
      method: "POST",
    }).then((r) => r.models),
  listSessions: (t: Target) =>
    req<{ sessions: Session[] }>(t, "/api/sessions").then((r) => r.sessions),
  getSummary: (t: Target, id: string) =>
    req<{ summary: SessionSummary }>(t, `/api/sessions/${id}/summary`).then((r) => r.summary),
  /** Generate and persist a new compact session-list title from the conversation. */
  regenerateSessionTitle: (t: Target, id: string) =>
    req<{ title: string }>(t, `/api/sessions/${id}/title/regenerate`, {
      method: "POST",
    }).then((r) => r.title),
  /**
   * Full conversation as a raw terminal transcript (ANSI included), as a Blob so
   * the browser can save it. No delta — always the complete recorded stream.
   */
  sessionTranscript: (t: Target, id: string) =>
    getDownload(t, `/api/sessions/${id}/transcript`),
  sessionUsage: (t: Target, id: string) =>
    req<{ usage: SessionUsage }>(t, `/api/sessions/${id}/usage`).then((r) => r.usage),
  createSession: (t: Target, body: CreateSessionBody) =>
    req<{ session: Session }>(t, "/api/sessions", {
      method: "POST",
      body: JSON.stringify(body),
    }).then((r) => r.session),
  /**
   * Fork a session into a new one carrying its context. Slow by nature — the
   * daemon may run an agent headlessly to write the handoff brief — so callers
   * should show progress rather than assume this returns promptly.
   */
  /** Give a running session a copilot. */
  startCopilot: (t: Target, id: string, body: CopilotBody) =>
    req<{ copilot_id: string; thread_id: number }>(t, `/api/sessions/${id}/copilot`, {
      method: "POST",
      body: JSON.stringify(body),
    }),
  forkSession: (t: Target, id: string, body: ForkSessionBody) =>
    req<{ session: Session }>(t, `/api/sessions/${id}/fork`, {
      method: "POST",
      body: JSON.stringify(body),
    }).then((r) => r.session),
  /**
   * End a session. The daemon refuses with 409 while the agent is working or
   * blocked on a prompt (a turn is in flight); `force` is the deliberate
   * override the stop dialog's "force stop" checkbox sends.
   */
  stopSession: (t: Target, id: string, force = false) =>
    req<{ session: Session }>(
      t,
      `/api/sessions/${id}/stop${force ? "?force=true" : ""}`,
      { method: "POST" },
    ).then((r) => r.session),
  resumeIndeterminate: (t: Target, ids: string[]) =>
    req<{ resumed: string[]; failed: Record<string, string> }>(
      t,
      "/api/sessions/resume-indeterminate",
      { method: "POST", body: JSON.stringify({ ids, confirm_no_orphans: true }) },
    ),
  archiveSession: (t: Target, id: string, force = false) =>
    req<{ session: Session }>(
      t,
      `/api/sessions/${id}/archive${force ? "?force=true" : ""}`,
      { method: "POST" },
    ).then((r) => r.session),
  /**
   * Drop the scrollback a live session's terminal replays on attach, keeping the
   * current screen. The recorded output and the agent's transcript keep
   * everything, so a later "Save conversation" still exports it all.
   */
  /**
   * Which of `paths` (as a terminal printed them: relative to the session's
   * working directory, `~`, absolute, or a `file://host/…` URL) name regular
   * files on the daemon host.
   * Entry `i` answers `paths[i]`, null when it names no file.
   */
  statHostFiles: (t: Target, id: string, paths: string[]) =>
    req<{ files: (HostFile | null)[] }>(t, `/api/sessions/${id}/files/stat`, {
      method: "POST",
      body: JSON.stringify({ paths }),
    }).then((r) => r.files),
  /**
   * The Markdown links to local files in the agent's latest replies, newest
   * first: for a TUI (an older Codex) that draws such a link as its label alone.
   * `target` is a path as `statHostFiles` takes it.
   */
  hostFileLinks: (t: Target, id: string) =>
    req<{ links: { label: string; target: string }[] }>(t, `/api/sessions/${id}/files/links`).then(
      (r) => r.links,
    ),
  /** A file on the daemon host, by a path its terminal printed, to save. */
  downloadHostFile: (t: Target, id: string, path: string) =>
    getDownload(t, `/api/sessions/${id}/files/download?path=${encodeURIComponent(path)}`),
  /**
   * An address for a file on the daemon host, by a path its terminal printed,
   * that the browser can load by itself: an HTML page, whose relative links work
   * from there, or a video or sound. It needs no token and expires. Not through a
   * relay, which wants its key on every request: the browser's own can't carry it.
   */
  hostPreviewUrl: (t: Target, id: string, path: string) =>
    previewUrl(t, `/api/sessions/${id}/files/page`, { path }),
  clearTerminalHistory: (t: Target, id: string) =>
    req<{ dropped_bytes: number }>(t, `/api/sessions/${id}/clear-history`, { method: "POST" }),
  ackAttention: (t: Target, id: string) =>
    req<{ session: Session }>(t, `/api/sessions/${id}/ack`, { method: "POST" }).then(
      (r) => r.session,
    ),
  /** Move a session right before another one of its workspace, or to the end. */
  moveSession: (t: Target, id: string, before: string | null) =>
    req<{ ok: boolean }>(t, `/api/sessions/${id}/move`, {
      method: "POST",
      body: JSON.stringify({ before }),
    }),
  deckPrompt: (t: Target, id: string) =>
    req<{ prompt: DeckPrompt | null }>(t, `/api/sessions/${id}/deck`).then(
      (r) => r.prompt,
    ),
  respondToDeckPrompt: (
    t: Target,
    id: string,
    revision: string,
    optionId: number,
  ) =>
    req<{ session: Session }>(t, `/api/sessions/${id}/deck/respond`, {
      method: "POST",
      body: JSON.stringify({ revision, option_id: optionId }),
    }).then((r) => r.session),
  resizeSession: (t: Target, id: string, rows: number, cols: number) =>
    req<{ ok: boolean }>(t, `/api/sessions/${id}/resize`, {
      method: "POST",
      body: JSON.stringify({ rows, cols }),
    }),
  scmStatus: (t: Target, id: string) =>
    req<{ status: ScmStatus }>(t, `/api/sessions/${id}/scm/status`).then((r) => r.status),
  scmDiscard: (t: Target, id: string, path: string) =>
    req<{ path: string }>(t, `/api/sessions/${id}/scm/discard`, {
      method: "POST",
      body: JSON.stringify({ path }),
    }).then((r) => r.path),
  scmDiff: (t: Target, id: string, path: string, untracked: boolean, commit?: string) =>
    req<{ path: string; diff: string }>(
      t,
      `/api/sessions/${id}/scm/diff?path=${encodeURIComponent(path)}&untracked=${untracked}` +
        (commit ? `&commit=${encodeURIComponent(commit)}` : ""),
    ).then((r) => r.diff),
  /**
   * One side of a changed file's image preview, as a Blob. `side` picks the
   * new content (`after`) or the prior version (`before`); a side with no
   * content (a new file's before, a deleted file's after) rejects with 404.
   */
  scmFile: (t: Target, id: string, path: string, side: "before" | "after", commit?: string) =>
    getBlob(
      t,
      `/api/sessions/${id}/scm/file?path=${encodeURIComponent(path)}&side=${side}` +
        (commit ? `&commit=${encodeURIComponent(commit)}` : ""),
    ),
  /**
   * Like `hostPreviewUrl`, for one side of a changed file: the same versions
   * `scmFile` has. A page from a commit loads that commit's files around it.
   */
  scmPreviewUrl: (
    t: Target,
    id: string,
    path: string,
    side: "before" | "after",
    commit?: string,
  ) => previewUrl(t, `/api/sessions/${id}/scm/page`, { path, side, commit }),
  /**
   * Whole-file text for the diff viewer's "view whole file" mode. `side` picks
   * the same versions `scmFile` does; a side with no content rejects with 404.
   */
  scmContent: (t: Target, id: string, path: string, side: "before" | "after", commit?: string) =>
    req<FileContent>(
      t,
      `/api/sessions/${id}/scm/content?path=${encodeURIComponent(path)}&side=${side}` +
        (commit ? `&commit=${encodeURIComponent(commit)}` : ""),
    ),
  scmLog: (t: Target, id: string, limit = 30) =>
    req<{ commits: Commit[] }>(t, `/api/sessions/${id}/scm/log?limit=${limit}`).then(
      (r) => r.commits,
    ),
  scmCommit: (t: Target, id: string, hash: string) =>
    req<{ commit: CommitDetail }>(
      t,
      `/api/sessions/${id}/scm/commit?hash=${encodeURIComponent(hash)}`,
    ).then((r) => r.commit),
  scmBranches: (t: Target, id: string) =>
    req<BranchList>(t, `/api/sessions/${id}/scm/branches`),
  scmFetch: (t: Target, id: string) =>
    req<{ output: string }>(t, `/api/sessions/${id}/scm/fetch`, { method: "POST" }).then(
      (r) => r.output,
    ),
  scmPull: (t: Target, id: string) =>
    req<{ output: string }>(t, `/api/sessions/${id}/scm/pull`, { method: "POST" }).then(
      (r) => r.output,
    ),
  scmPush: (t: Target, id: string) =>
    req<{ output: string }>(t, `/api/sessions/${id}/scm/push`, { method: "POST" }).then(
      (r) => r.output,
    ),
  scmDetachBranch: (t: Target, id: string) =>
    req<{ branch: string; attached: false }>(t, `/api/sessions/${id}/scm/detach-branch`, {
      method: "POST",
    }).then((r) => r.branch),
  scmAttachBranch: (t: Target, id: string) =>
    req<{ branch: string; attached: true }>(t, `/api/sessions/${id}/scm/attach-branch`, {
      method: "POST",
    }).then((r) => r.branch),
  scmRebase: (t: Target, id: string, onto: string) =>
    req<ScmOpReport>(t, `/api/sessions/${id}/scm/rebase`, {
      method: "POST",
      body: JSON.stringify({ onto }),
    }).then(scmOpReport),
  scmMerge: (t: Target, id: string, target: string) =>
    req<ScmOpReport>(t, `/api/sessions/${id}/scm/merge`, {
      method: "POST",
      body: JSON.stringify({ target }),
    }).then(scmOpReport),
  listWorkspaces: (t: Target) =>
    req<{ workspaces: Workspace[] }>(t, "/api/workspaces").then((r) => r.workspaces),
  addWorkspace: (t: Target, name: string, root_path: string) =>
    req<{ workspace: Workspace }>(t, "/api/workspaces", {
      method: "POST",
      body: JSON.stringify({ name, root_path }),
    }).then((r) => r.workspace),
  /**
   * Clone a remote repository into a new folder on the daemon host and register
   * it as a workspace. Empty `parent` means the daemon user's home, empty
   * `folder` the name git picks from the URL, empty `name` the folder's name.
   * Answers when the clone has finished.
   */
  cloneWorkspace: (
    t: Target,
    body: { url: string; parent: string; folder: string; name: string },
  ) =>
    req<{ workspace: Workspace }>(t, "/api/workspaces/clone", {
      method: "POST",
      body: JSON.stringify(body),
    }).then((r) => r.workspace),
  removeWorkspace: (t: Target, id: string) =>
    req<{ ok: boolean }>(t, `/api/workspaces/${id}`, { method: "DELETE" }),
  cleanupWorktrees: (t: Target, id: string, force: boolean) =>
    req<{ report: WorktreeCleanupReport }>(
      t,
      `/api/workspaces/${id}/cleanup-worktrees?force=${force}`,
      { method: "POST" },
    ).then((r) => r.report),
  initWorkspaceGit: (t: Target, id: string) =>
    req<{ workspace: Workspace }>(t, `/api/workspaces/${id}/init-git`, {
      method: "POST",
    }).then((r) => r.workspace),
  forum: (t: Target, workspaceId: string) =>
    req<ForumListing>(t, `/api/workspaces/${workspaceId}/forum`),
  forumThread: (t: Target, workspaceId: string, threadId: number) =>
    req<{ thread: ForumThread; posts: ForumPost[] }>(
      t,
      `/api/workspaces/${workspaceId}/forum/threads/${threadId}`,
    ),
  forumCreateThread: (
    t: Target,
    workspaceId: string,
    body: { kind: ForumKind; title: string; body: string },
  ) =>
    req<{ thread: ForumThread; post: ForumPost }>(
      t,
      `/api/workspaces/${workspaceId}/forum/threads`,
      { method: "POST", body: JSON.stringify(body) },
    ),
  forumReply: (
    t: Target,
    workspaceId: string,
    threadId: number,
    body: { kind: ForumKind; body: string },
  ) =>
    req<{ thread: ForumThread; post: ForumPost }>(
      t,
      `/api/workspaces/${workspaceId}/forum/threads/${threadId}/posts`,
      { method: "POST", body: JSON.stringify(body) },
    ),
  forumPromptable: (t: Target, workspaceId: string) =>
    req<{ sessions: ForumPromptable[] }>(t, `/api/workspaces/${workspaceId}/forum/agents`).then(
      (r) => r.sessions,
    ),
  forumNotify: (t: Target, workspaceId: string, threadId: number, sessionIds: string[]) =>
    req<{ queued: string[]; skipped: string[] }>(
      t,
      `/api/workspaces/${workspaceId}/forum/threads/${threadId}/notify`,
      { method: "POST", body: JSON.stringify({ session_ids: sessionIds }) },
    ),
  /** Archive a topic (read-only to everyone) or open it again. */
  forumArchive: (t: Target, workspaceId: string, threadId: number, archived: boolean) =>
    req<{ thread: ForumThread }>(
      t,
      `/api/workspaces/${workspaceId}/forum/threads/${threadId}/archive`,
      { method: "POST", body: JSON.stringify({ archived }) },
    ).then((r) => r.thread),
  forumDeleteThread: (t: Target, workspaceId: string, threadId: number) =>
    req<{ ok: boolean }>(t, `/api/workspaces/${workspaceId}/forum/threads/${threadId}`, {
      method: "DELETE",
    }),
  workspaceBranches: (t: Target, id: string) =>
    req<BranchList>(t, `/api/workspaces/${id}/branches`),
  workspaceBranchOverview: (t: Target, id: string) =>
    req<{ overview: WorkspaceBranches }>(
      t,
      `/api/workspaces/${id}/branches/overview`,
    ).then((r) => r.overview),
  deleteWorkspaceBranch: (t: Target, id: string, branch: string, force = false) =>
    req<{ ok: boolean }>(t, `/api/workspaces/${id}/branches/delete`, {
      method: "POST",
      body: JSON.stringify({ branch, force }),
    }),
  mergeWorkspaceBranches: (t: Target, id: string, source: string, target: string) =>
    req<{ output: string }>(t, `/api/workspaces/${id}/branches/merge`, {
      method: "POST",
      body: JSON.stringify({ source, target }),
    }).then((r) => r.output),
  rebaseWorkspaceBranch: (t: Target, id: string, branch: string, onto: string) =>
    req<{ output: string }>(t, `/api/workspaces/${id}/branches/rebase`, {
      method: "POST",
      body: JSON.stringify({ branch, onto }),
    }).then((r) => r.output),
  sessionWorkspace: (t: Target, id: string) =>
    req<{ instance: WorkspaceInstance | null }>(t, `/api/sessions/${id}/workspace`).then(
      (r) => r.instance,
    ),
  cleanupInstance: (t: Target, id: string, force: boolean) =>
    req<{ ok: boolean }>(t, `/api/sessions/${id}/cleanup?force=${force}`, {
      method: "POST",
    }),
  vscodeTarget: (t: Target, id: string) =>
    req<VscodeTarget>(t, `/api/sessions/${id}/vscode-target`),
  fsList: (t: Target, path: string, showHidden: boolean) =>
    req<FsListing>(
      t,
      `/api/fs/list?path=${encodeURIComponent(path)}&show_hidden=${showHidden}`,
    ),
  fsMkdir: (t: Target, parent: string, name: string) =>
    req<{ path: string }>(t, "/api/fs/mkdir", {
      method: "POST",
      body: JSON.stringify({ parent, name }),
    }).then((r) => r.path),
  getConfig: (t: Target) => req<ConfigView>(t, "/api/config"),
  putConfig: (t: Target, body: ConfigUpdate) =>
    req<ConfigView>(t, "/api/config", { method: "PUT", body: JSON.stringify(body) }),
  /** Apply the host's saved settings now; the daemon may restart itself. */
  applyConfig: (t: Target) =>
    req<{ apply: ApplyStatus | null }>(t, "/api/config/apply", { method: "POST" }),
  enrollmentToken: (t: Target) =>
    req<{ enrollment_token: string }>(t, "/api/auth/enrollment-token").then(
      (r) => r.enrollment_token,
    ),
  /**
   * Upload a pasted/dropped/picked attachment of any type; the daemon stores it
   * under the session's working directory and returns the path to inject into
   * the terminal. `name` is advisory — it only shapes the stored filename (the
   * daemon sanitises it and picks the directory itself). A clipboard image is a
   * bare Blob with no name, so it's optional.
   */
  uploadAttachment: (t: Target, id: string, blob: Blob, name?: string, onProgress?: UploadProgress) =>
    postBlob(
      t,
      `/api/sessions/${id}/paste` + (name ? `?name=${encodeURIComponent(name)}` : ""),
      blob,
      onProgress,
    ),
  /**
   * Upload a file into the session's workspace, under `uploads/`. Unlike
   * `uploadAttachment`, the stored name is the one given — no uuid — so the path
   * stays predictable and the agent can find the file by listing the directory
   * instead of being handed a path.
   *
   * That makes a name collision meaningful, so the daemon refuses one with `409`
   * rather than overwriting: the caller's cue to confirm a replace and retry
   * with `force`. A directory in the way comes back `400`, since no confirm
   * would make that retry succeed.
   */
  uploadToWorkspace: (
    t: Target,
    id: string,
    blob: Blob,
    name: string,
    force = false,
    onProgress?: UploadProgress,
  ) =>
    postBlob(
      t,
      `/api/sessions/${id}/upload?name=${encodeURIComponent(name)}` +
        (force ? "&force=true" : ""),
      blob,
      onProgress,
    ),
  removeWorkspaceUpload: (t: Target, id: string, name: string) =>
    req<{ ok: boolean }>(t, `/api/sessions/${id}/upload?name=${encodeURIComponent(name)}`, {
      method: "DELETE",
    }),
};

/**
 * A host's saved startup configuration (`<data_dir>/startup.conf`), as the
 * daemon's `GET /api/config` or the UI server's `GET /__asm/config` returns it.
 * Secret keys are never sent back: `secrets` only says whether each is set.
 */
export interface ConfigView {
  /** Who served it: a daemon, or the Vite server this page came from. */
  source: "daemon" | "ui";
  hostname: string;
  /** The file on that host. */
  path: string;
  /** False until something saved it; `values` then reflect the process env. */
  exists: boolean;
  /** Change token to send back with an edit; null when there is no file. */
  revision: string | null;
  values: Partial<Record<ConfigKey, string>>;
  secrets: Partial<Record<ConfigKey, boolean>>;
  /** Saved but not yet applied by the scripts; null when unknown. */
  pending: ConfigKey[] | null;
  /** UI server only: whether scripts/start.sh launched it. */
  managed?: boolean;
  /**
   * Whether this host can apply saved settings now (`POST …/apply`): only a
   * process started by scripts/start.sh can. Absent on older hosts.
   */
  can_apply?: boolean;
  /** The last apply on this host, or null if it never applied. */
  apply?: ApplyStatus | null;
}

/** Progress of an "apply now" (scripts/apply-config.sh) on one host. */
export interface ApplyStatus {
  state: "running" | "ok" | "failed";
  /** Unix seconds. */
  started_at: number;
  finished_at: number | null;
  exit_code: number | null;
  /** The end of the run's output, when it failed. */
  log_tail: string | null;
}

export interface ConfigUpdate {
  revision: string | null;
  /** Settings to change; a secret key that is absent keeps its value. */
  values: Partial<Record<ConfigKey, string>>;
}

/** The UI server's endpoint (see client/vite.config-api.ts). */
const UI_CONFIG_PATH = "/__asm/config";

/**
 * This page's own server's config, or null when that server has none — the
 * daemon serving a packaged build, or a Vite from before the endpoint (whose
 * SPA fallback answers with index.html, hence the content check).
 */
export async function getUiServerConfig(): Promise<ConfigView | null> {
  let res: Response;
  try {
    res = await fetch(UI_CONFIG_PATH, { headers: { accept: "application/json" } });
  } catch {
    return null;
  }
  if (!res.ok || !(res.headers.get("content-type") ?? "").includes("application/json")) return null;
  const body = (await res.json().catch(() => null)) as ConfigView | null;
  return body?.source === "ui" ? body : null;
}

/** Apply the UI server's saved settings now (it may restart itself, reloading this page). */
export async function applyUiServerConfig(): Promise<{ apply: ApplyStatus | null }> {
  let res: Response;
  try {
    res = await fetch(`${UI_CONFIG_PATH}/apply`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: "{}",
    });
  } catch {
    throw unreachableError("");
  }
  if (!res.ok) {
    const { msg } = await errorMessage(res);
    throw Object.assign(new Error(msg), { status: res.status });
  }
  return res.json() as Promise<{ apply: ApplyStatus | null }>;
}

export async function putUiServerConfig(body: ConfigUpdate): Promise<ConfigView> {
  let res: Response;
  try {
    res = await fetch(UI_CONFIG_PATH, {
      method: "PUT",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(body),
    });
  } catch {
    throw unreachableError("");
  }
  if (!res.ok) {
    const { msg } = await errorMessage(res);
    throw Object.assign(new Error(msg), { status: res.status });
  }
  return res.json() as Promise<ConfigView>;
}

/**
 * A WebSocket URL on the daemon behind `t`. Preserves any path prefix (e.g.
 * `/n/<node_id>` for a relayed daemon — dropping it would bypass the relay
 * route), and carries the credentials as query params because browsers cannot
 * set headers on a WebSocket.
 */
function wsUrl(t: Target, path: string, extra: string[] = []): string {
  let base: string;
  if (t.baseUrl) {
    const u = new URL(t.baseUrl);
    const proto = u.protocol === "https:" ? "wss" : "ws";
    // Strip a trailing slash so we don't double it before `/api`.
    const prefix = u.pathname.replace(/\/$/, "");
    base = `${proto}://${u.host}${prefix}`;
  } else {
    const proto = location.protocol === "https:" ? "wss" : "ws";
    base = `${proto}://${location.host}`;
  }
  const params: string[] = [];
  if (t.token) params.push(`access_token=${encodeURIComponent(t.token)}`);
  if (t.relayKey) params.push(`relay_key=${encodeURIComponent(t.relayKey)}`);
  params.push(...extra);
  const query = params.length ? `?${params.join("&")}` : "";
  return `${base}${path}${query}`;
}

/**
 * The session's terminal stream. `replayBytes` is this browser's replay budget
 * (terminalPrefs.ts): how much raw history the attach snapshot, or an ended
 * session's history frame, may carry. The daemon clamps it.
 */
/** `wheel` asks the daemon to follow the attach snapshot with a
 *  `{"t":"wheel","up":N}` text frame: how far back the session's app is
 *  scrolled (see TerminalView). A daemon that predates it ignores the param. */
export function streamUrl(
  t: Target,
  id: string,
  opts: { replayBytes?: number; wheel?: boolean } = {},
): string {
  const extra = opts.replayBytes ? [`replay=${Math.floor(opts.replayBytes)}`] : [];
  if (opts.wheel) extra.push("wheel=true");
  return wsUrl(t, `/api/sessions/${id}/stream`, extra);
}

/** The daemon's session-list push channel (see useDaemonEvents.ts). */
export function eventsUrl(t: Target): string {
  return wsUrl(t, "/api/events");
}

/** One node the relay knows about (mirrors asm-relay's NodeEntry). */
export interface RelayNode {
  node_id: string;
  label: string;
  kind: "leaf" | "gateway";
  via: string | null;
  online: boolean;
  last_seen: string;
}

/** Discover the nodes registered with a relay (requires the relay access key). */
export async function listRelayNodes(url: string, accessKey: string): Promise<RelayNode[]> {
  const b = url.replace(/\/$/, "");
  let res: Response;
  try {
    res = await fetch(b + "/nodes", { headers: { "X-ASM-Relay-Key": accessKey } });
  } catch {
    throw new Error(i18n.t("api.unreachableAt", { baseUrl: url }));
  }
  if (!res.ok) {
    if (res.status === 401) throw new Error(i18n.t("relay.errBadKey"));
    throw new Error(`${res.status} ${res.statusText}`);
  }
  const body = (await res.json()) as { nodes: RelayNode[] };
  return body.nodes ?? [];
}

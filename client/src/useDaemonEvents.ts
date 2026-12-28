import { useEffect } from "react";
import { create } from "zustand";
import { QueryClient, useQueryClient } from "@tanstack/react-query";
import { eventsUrl, JobNeed } from "./api";
import { DaemonConn, targetOf, useConnStore } from "./connectionStore";

/**
 * The daemon's push channel for the session list (`GET /api/events`, contract
 * in docs/session-events.md). The list is still fetched over HTTP — this only
 * says *when*:
 *
 * - `attached` frames carry the full set of sessions some client is attached
 *   to. It overrides each polled session's `attached` (see useDaemonStates),
 *   so "in use" flips the moment a terminal attaches or lets go anywhere,
 *   without waiting for a poll.
 * - a `sessions` frame means the list changed (created, status, attention,
 *   title, workspaces); the list is re-fetched at once.
 * - a `jobs` frame says how full the host's job queue is, for the Jobs button,
 *   which sessions have jobs in it, and what in it waits for the user; an open
 *   Jobs view fetches again.
 *
 * While a daemon's socket is open its poll drops to a slow fallback; when the
 * socket is down (or the daemon predates it) the 1.5 s poll is back in charge.
 */
interface EventsState {
  /** Per daemon id: the pushed attached set, present only while its socket is open. */
  attached: Record<string, ReadonlySet<string>>;
  setAttached(daemonId: string, ids: ReadonlySet<string> | null): void;
  /** Per daemon id: its job queue. Kept while the socket reconnects. */
  jobs: Record<string, JobsSummary>;
  setJobs(daemonId: string, jobs: JobsSummary): void;
}

/** Absent for a host that has no queue. */
export interface JobsSummary {
  running: number;
  waiting: number;
  /** What waits for the user. */
  needs: number;
  /** The same, one by one. */
  asks: JobAsk[];
  /** By session id. Only sessions that have jobs. */
  sessions: Record<string, SessionJobs>;
}

/** Something in a job queue that waits for the user. */
export interface JobAsk {
  /** `other`: from a daemon that only counts them. */
  kind: JobNeed["kind"] | "other";
  /** The job's number, or that of the stuck state. */
  num?: number;
  /** What to call the job. */
  job?: string | null;
  service?: string | null;
  /** The session whose job it is. */
  session?: string | null;
}

/** One session's jobs. Sizes in bytes. */
export interface SessionJobs {
  /** Paused ones included. */
  running: number;
  paused: number;
  waiting: number;
  /** Reserved by those that run, and asked for by those that wait. */
  ram: number;
  ram_asked: number;
}

/** The job queue of one daemon's host. */
export const jobsQueryKey = (daemonId: string) => ["jobs", daemonId] as const;

export const useEventsStore = create<EventsState>((set) => ({
  attached: {},
  setAttached: (daemonId, ids) =>
    set((s) => {
      // A socket that keeps failing (an older daemon) clears an entry that is
      // already absent on every retry: not a change, so no re-render.
      if (!ids && !(daemonId in s.attached)) return s;
      const attached = { ...s.attached };
      if (ids) attached[daemonId] = ids;
      else delete attached[daemonId];
      return { attached };
    }),
  jobs: {},
  setJobs: (daemonId, jobs) => set((s) => ({ jobs: { ...s.jobs, [daemonId]: jobs } })),
}));

/** The session-list query of one daemon (shared with useDaemonStates). */
export const daemonQueryKey = (d: DaemonConn) =>
  ["daemon", d.id, d.baseUrl, d.token, d.relayKey ?? null] as const;

/**
 * Keep one events socket open per connected daemon. Mount once, at the root:
 * every component reads the result through useDaemonStates.
 */
export function useDaemonEvents(): void {
  const daemons = useConnStore((s) => s.daemons);
  const qc = useQueryClient();
  // Reconnect only when something the socket depends on changes — not on, say,
  // a label edit, which also hands us a new `daemons` array.
  const wanted = daemons.filter((d) => d.connected);
  const key = JSON.stringify(wanted.map(daemonQueryKey));
  useEffect(() => {
    const stops = wanted.map((d) => listen(d, qc));
    return () => stops.forEach((stop) => stop());
    // `key` covers `wanted`: it is the part of it the sockets depend on.
  }, [key, qc]);
}

function listen(d: DaemonConn, qc: QueryClient): () => void {
  const queryKey = daemonQueryKey(d);
  const store = useEventsStore.getState;
  let ws: WebSocket | null = null;
  let stopped = false;
  let failures = 0;
  let timer: number | undefined;

  // Re-fetch the list now. A fetch already in flight may have read the daemon
  // before the change it is being told about, so join it and then fetch once
  // more; hints that land meanwhile collapse into that one extra fetch.
  let pulling = false;
  let again = false;
  const pull = async () => {
    if (pulling) {
      again = true;
      return;
    }
    pulling = true;
    try {
      do {
        again = false;
        const opts = { cancelRefetch: false };
        if (qc.isFetching({ queryKey, exact: true }))
          await qc.refetchQueries({ queryKey, exact: true }, opts);
        await qc.refetchQueries({ queryKey, exact: true }, opts);
      } while (again && !stopped);
    } finally {
      pulling = false;
    }
  };

  const connect = () => {
    if (stopped) return;
    const sock = new WebSocket(eventsUrl(targetOf(d)));
    ws = sock;
    sock.onmessage = (ev) => {
      let m: { t?: string; attached?: unknown; ids?: unknown } & Partial<JobsSummary>;
      try {
        m = JSON.parse(String(ev.data));
      } catch {
        return;
      }
      if (m.t === "hello" || m.t === "attached") {
        const ids = m.t === "hello" ? m.attached : m.ids;
        if (Array.isArray(ids)) store().setAttached(d.id, new Set(ids.map(String)));
        // Whatever changed while nobody was listening is only in a fresh fetch.
        if (m.t === "hello") {
          failures = 0;
          void pull();
        }
      } else if (m.t === "sessions") {
        void pull();
      } else if (m.t === "jobs") {
        // Without numbers when another daemon keeps the queue.
        const { running = 0, waiting = 0, needs = 0, sessions = {} } = m;
        const asks: JobAsk[] = m.asks ?? (needs ? [{ kind: "other" }] : []);
        store().setJobs(d.id, { running, waiting, needs, asks, sessions });
        void qc.invalidateQueries({ queryKey: jobsQueryKey(d.id) });
      }
      // Any other `t` is from a newer daemon: ignore it.
    };
    sock.onclose = () => {
      if (ws !== sock) return;
      ws = null;
      store().setAttached(d.id, null); // back to the polled `attached`
      if (stopped) return;
      // A daemon that predates /api/events fails every time; back off to a
      // retry every 30 s rather than hammering it.
      timer = window.setTimeout(connect, Math.min(30_000, 1000 * 2 ** failures++));
    };
  };
  connect();

  return () => {
    stopped = true;
    window.clearTimeout(timer);
    const sock = ws;
    ws = null;
    sock?.close();
    store().setAttached(d.id, null);
  };
}

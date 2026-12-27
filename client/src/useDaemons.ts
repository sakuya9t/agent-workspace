import { keepPreviousData, useQueries } from "@tanstack/react-query";
import { api, Health, PluginInfo, Session, Workspace } from "./api";
import { DaemonConn, targetOf, useConnStore } from "./connectionStore";
import { daemonQueryKey, useEventsStore } from "./useDaemonEvents";

/** List poll for a daemon whose changes are not being pushed to us. */
const POLL_MS = 1500;
/**
 * List poll while the daemon's events socket is open (useDaemonEvents). Pushes
 * cover attachment, status, attention, titles and workspaces; this only
 * catches what no push announces — an agent re-titling itself mid-run, the
 * "last active" clock.
 */
const PUSHED_POLL_MS = 10_000;

export interface DaemonBundle {
  health: Health;
  sessions: Session[];
  workspaces: Workspace[];
}

export interface DaemonState {
  daemon: DaemonConn;
  data?: DaemonBundle;
  error: unknown;
  isLoading: boolean;
}

/**
 * Why the last poll of each daemon failed, by query key; gone once one works.
 * TanStack drops the error of a query without data as soon as it fetches
 * again, so on its own a refused host flips to "connecting" with every poll,
 * and what is being typed into its sign-in field goes with it.
 */
const lastErrors = new Map<string, unknown>();
const errorKey = (d: DaemonConn) => JSON.stringify(daemonQueryKey(d));

/**
 * Polls every connected daemon in parallel and returns their health, sessions,
 * and workspaces. TanStack dedupes by query key, so multiple components calling
 * this share one set of requests per daemon.
 */
export function useDaemonStates(): DaemonState[] {
  const daemons = useConnStore((s) => s.daemons);
  const pushed = useEventsStore((s) => s.attached);
  const results = useQueries({
    queries: daemons.map((d) => ({
      queryKey: daemonQueryKey(d),
      queryFn: async (): Promise<DaemonBundle> => {
        const t = targetOf(d);
        try {
          const [health, sessions, workspaces] = await Promise.all([
            api.health(t),
            api.listSessions(t),
            api.listWorkspaces(t),
          ]);
          lastErrors.delete(errorKey(d));
          return { health, sessions, workspaces };
        } catch (e) {
          lastErrors.set(errorKey(d), e);
          throw e;
        }
      },
      // A disconnected host stays in the list but is not polled.
      enabled: d.connected,
      refetchInterval: d.connected ? (pushed[d.id] ? PUSHED_POLL_MS : POLL_MS) : (false as const),
      // Keep polling while the tab is backgrounded — the tab alert (blinking
      // title + warning favicon, see useTabAlert) exists precisely to flag a
      // session that gets blocked while the user is browsing something else,
      // and TanStack's default pauses interval refetches for unfocused tabs.
      // (Browsers throttle background timers, so the effective rate degrades
      // gracefully rather than costing a poll every 1.5s forever.)
      refetchIntervalInBackground: true,
      // Keep the last good data during a refetch (and across token/URL changes)
      // so the panel never blanks between polls.
      placeholderData: keepPreviousData,
      // A transient poll failure keeps the previous data (see SessionList: the
      // tree only shows "unreachable" when there is no cached data at all), so a
      // single dropped LAN poll doesn't flash the UI.
      retry: false,
    })),
  });
  return daemons.map((d, i) => ({
    daemon: d,
    data: withAttached(results[i].data, pushed[d.id]),
    error: results[i].error ?? (results[i].data ? null : (lastErrors.get(errorKey(d)) ?? null)),
    isLoading: results[i].isLoading,
  }));
}

const overlaid = new WeakMap<DaemonBundle, { ids: ReadonlySet<string>; out: DaemonBundle }>();

/**
 * The polled list with `attached` taken from the pushed set. The push is the
 * fresher source: a poll that was already in flight when a client attached
 * would otherwise put the stale value back. Memoized per (poll, push), so the
 * many components reading this share one object until either changes.
 */
function withAttached(data: DaemonBundle | undefined, ids: ReadonlySet<string> | undefined) {
  if (!data || !ids) return data;
  const hit = overlaid.get(data);
  if (hit && hit.ids === ids) return hit.out;
  const out = {
    ...data,
    sessions: data.sessions.map((s) =>
      !!s.attached === ids.has(s.id) ? s : { ...s, attached: ids.has(s.id) },
    ),
  };
  overlaid.set(data, { ids, out });
  return out;
}

/**
 * Which agents each connected daemon has installed, keyed by daemon id — used to
 * decide whether a session can be forked at all (there must be an agent to fork
 * into).
 *
 * Kept off the 1.5s session poll deliberately: the set of installed binaries does
 * not change while you work, and polling it at that rate would be pure waste. The
 * query key matches the new-session dialog's, so the two share one request per
 * host.
 */
export function useDaemonPlugins(): Record<string, PluginInfo[]> {
  const daemons = useConnStore((s) => s.daemons);
  const results = useQueries({
    queries: daemons.map((d) => ({
      queryKey: ["plugins", targetOf(d).baseUrl],
      queryFn: () => api.listPlugins(targetOf(d)),
      enabled: d.connected,
      staleTime: 5 * 60_000,
      retry: false,
    })),
  });
  const byDaemon: Record<string, PluginInfo[]> = {};
  daemons.forEach((d, i) => {
    if (results[i].data) byDaemon[d.id] = results[i].data as PluginInfo[];
  });
  return byDaemon;
}

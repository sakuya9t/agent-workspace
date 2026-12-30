import { useMemo } from "react";
import { TFunction } from "i18next";
import { create } from "zustand";
import { DaemonConn, useConnStore } from "./connectionStore";
import { JobAsk, JobsSummary, useEventsStore } from "./useDaemonEvents";

/** One ask, and which host's queue has it. */
export interface HostAsk extends JobAsk {
  daemonId: string;
  key: string;
}

/** What the user put off. Until it is settled: if it comes again, it is new. */
const useLaterStore = create<{ later: ReadonlySet<string> }>(() => ({ later: new Set() }));

export function putOff(asks: HostAsk[]) {
  useLaterStore.setState((s) => ({ later: new Set([...s.later, ...asks.map((a) => a.key)]) }));
}

useEventsStore.subscribe(({ jobs }) => {
  const { later } = useLaterStore.getState();
  if (!later.size) return;
  const there = new Set(allAsks(jobs).map((a) => a.key));
  const kept = [...later].filter((k) => there.has(k));
  if (kept.length < later.size) useLaterStore.setState({ later: new Set(kept) });
});

type Jobs = ReturnType<typeof useEventsStore.getState>["jobs"];
type Daemons = ReturnType<typeof useConnStore.getState>["daemons"];

/** A host that isn't connected any more keeps its last summary: not that one. */
function allAsks(jobs: Jobs, daemons: Daemons = useConnStore.getState().daemons): HostAsk[] {
  return daemons
    .filter((d) => d.connected)
    .flatMap((d) =>
      (jobs[d.id]?.asks ?? []).map((a) => ({ ...a, daemonId: d.id, key: `${d.id} ${a.kind} ${a.num ?? ""}` })),
    );
}

/** The connected hosts that have a job queue, in the order of the session list. */
export function useJobQueues(): { daemon: DaemonConn; jobs: JobsSummary }[] {
  const jobs = useEventsStore((s) => s.jobs);
  const daemons = useConnStore((s) => s.daemons);
  return useMemo(
    () => daemons.filter((d) => d.connected && jobs[d.id]).map((daemon) => ({ daemon, jobs: jobs[daemon.id] })),
    [jobs, daemons],
  );
}

/** What the job queues of all hosts want to know, without what was put off. */
export function useJobAsks(): HostAsk[] {
  const jobs = useEventsStore((s) => s.jobs);
  const daemons = useConnStore((s) => s.daemons);
  const later = useLaterStore((s) => s.later);
  return useMemo(() => allAsks(jobs, daemons).filter((a) => !later.has(a.key)), [jobs, daemons, later]);
}

/** What waits for the user about a job of this session. Put off or not. */
export function useSessionAsk(daemonId: string, sessionId: string): JobAsk | undefined {
  return useEventsStore((s) => s.jobs[daemonId]?.asks.find((a) => a.session === sessionId));
}

export function askText(t: TFunction, { kind, job, service }: JobAsk): string {
  // The Jobs view has these two in the same words.
  const key = kind === "review" ? "jobs.unanswered" : kind === "outside" ? "jobs.outside" : (`jobs.notice.${kind}` as const);
  return t(key, { job: job ?? "", service: service ?? "" });
}

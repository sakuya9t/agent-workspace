import { DragEvent, KeyboardEvent as KeyPress, ReactNode, useEffect, useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { api, HostJob, HostJobs, JobGpu, JobService, JobWay } from "../api";
import { DaemonConn, daemonLabel, Target, targetOf, useConnStore } from "../connectionStore";
import { formatSize } from "../format";
import { relTime } from "../i18n/time";
import { useUiStore } from "../store";
import { jobsQueryKey } from "../useDaemonEvents";
import { useDaemonStates } from "../useDaemons";
import { useJobQueues } from "../useJobAsks";
import { JobShare } from "./JobShare";

/**
 * The Jobs view: what a host's job queue runs, what waits and why, and the
 * user's say over it (docs/job-queue.md → The Jobs view). One host at a time.
 * The queue decides by rule; everything here overrules it, and the session that
 * owns a job is told.
 */
export function JobsDialog() {
  const daemonId = useUiStore((s) => s.jobsDaemonId);
  const daemon = useConnStore((s) => s.daemons.find((d) => d.id === daemonId));
  return daemon ? <JobsFrame daemon={daemon} /> : null;
}

/** What stays while the user goes from one host's queue to another's. */
function JobsFrame({ daemon }: { daemon: DaemonConn }) {
  const { t } = useTranslation();
  const show = useUiStore((s) => s.setJobsDaemon);
  const [tab, setTab] = useState<Tab>("queue");

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => e.key === "Escape" && show(null);
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [show]);

  return (
    <div className="modal-backdrop" onClick={() => show(null)}>
      <div
        className="modal jobs-modal"
        role="dialog"
        aria-label={t("jobs.title")}
        onClick={(e) => e.stopPropagation()}
      >
        <div className="modal-title">
          <span>{t("jobs.title")}</span>
          <HostPicker daemon={daemon} pick={show} />
          <button className="btn tiny" onClick={() => show(null)}>
            {t("common.close")}
          </button>
        </div>
        <JobsView key={daemon.id} daemon={daemon} tab={tab} setTab={setTab} />
      </div>
    </div>
  );
}

/** Whose queue it is. Says of each host how much is in it, to know where to look. */
function HostPicker({ daemon, pick }: { daemon: DaemonConn; pick: (id: string) => void }) {
  const { t } = useTranslation();
  const queues = useJobQueues();
  // The one on show may have lost its connection.
  const there = queues.some((q) => q.daemon.id === daemon.id);
  return (
    <select
      className="input jobs-host"
      aria-label={t("jobs.host")}
      title={t("jobs.host")}
      value={daemon.id}
      onChange={(e) => pick(e.target.value)}
    >
      {!there && <option value={daemon.id}>{daemonLabel(daemon)}</option>}
      {queues.map(({ daemon: d, jobs: { running, waiting, needs } }) => (
        <option key={d.id} value={d.id}>
          {[
            daemonLabel(d),
            running + waiting > 0 && t("jobs.hostJobs", { running, waiting }),
            needs > 0 && t("jobs.needsCount", { count: needs }),
          ]
            .filter(Boolean)
            .join(" · ")}
        </option>
      ))}
    </select>
  );
}

// The same in every language.
const RESTART_MANAGER = "sudo systemctl start user@$(id -u).service";
const SIGN = { up: "↑", down: "↓", front: "⤒", less: "−", more: "+", grip: "⠿" };

/** A panel opened under one job, before something that can't be taken back. */
type Panel = "start" | "stop" | "keep" | "extend" | "way";
interface Ctx {
  target: Target;
  data: HostJobs;
  busy: boolean;
  act: (run: () => Promise<unknown>) => void;
  /** Whose: a job by its number, a service by its name. */
  panel: { num: number | string; kind: Panel } | null;
  open: (num: number | string, kind: Panel) => void;
  close: () => void;
  /** Opens the owning session, when this page can show it. */
  sessionOf: (j: { session: string | null }) => (() => void) | null;
}

function JobsView({ daemon, tab, setTab }: { daemon: DaemonConn; tab: Tab; setTab: (to: Tab) => void }) {
  const { t } = useTranslation();
  const close = useUiStore((s) => s.setJobsDaemon);
  const setActive = useUiStore((s) => s.setActive);
  const qc = useQueryClient();
  const target = targetOf(daemon);
  const queryKey = jobsQueryKey(daemon.id);
  // Changes are pushed. What is held and free moves all the time.
  const { data, error, isLoading } = useQuery({
    queryKey,
    queryFn: () => api.listJobs(target),
    retry: false,
    refetchInterval: 3000,
  });
  const action = useMutation({
    mutationFn: (run: () => Promise<unknown>) => run(),
    onSuccess: () => setPanel(null),
    onSettled: () => qc.invalidateQueries({ queryKey }),
  });
  const [panel, setPanel] = useState<Ctx["panel"]>(null);
  const sessions = useDaemonStates().find((s) => s.daemon.id === daemon.id)?.data?.sessions;

  const ctx: Ctx | null = data
    ? {
        target,
        data,
        busy: action.isPending,
        act: (run) => action.mutate(run),
        panel,
        open: (num, kind) => {
          action.reset();
          setPanel(panel?.num === num && panel.kind === kind ? null : { num, kind });
        },
        close: () => setPanel(null),
        sessionOf: (j) => {
          if (!j.session || !sessions?.some((s) => s.id === j.session)) return null;
          const ref = { daemonId: daemon.id, sessionId: j.session };
          return () => {
            setActive(ref);
            close(null);
          };
        },
      }
    : null;

  return (
    <>
      <Tabs tab={tab} pick={setTab} needs={!!data?.needs.length} />
      <div className="jobs-body" role="tabpanel" id="jobs-panel" aria-labelledby={`jobs-tab-${tab}`}>
        {isLoading && <div className="dim">{t("jobs.loading")}</div>}
        {error && <div className="error">{(error as Error).message}</div>}
        {action.error && (
          <div className="error" role="alert">
            {(action.error as Error).message}
          </div>
        )}
        {ctx && tab === "queue" && <Queue c={ctx} />}
        {ctx && tab === "metrics" && (
          <JobShare target={target} daemonId={daemon.id} sessionOf={ctx.sessionOf} />
        )}
      </div>
    </>
  );
}

const TABS = ["queue", "metrics"] as const;
type Tab = (typeof TABS)[number];

/** `needs`: something in the queue waits for the user, whichever tab is open. */
function Tabs(p: { tab: Tab; pick: (to: Tab) => void; needs: boolean }) {
  const { t } = useTranslation();
  const onKey = (e: KeyPress<HTMLDivElement>) => {
    if (e.key !== "ArrowLeft" && e.key !== "ArrowRight") return;
    e.preventDefault();
    const to = TABS[(TABS.indexOf(p.tab) + 1) % TABS.length];
    p.pick(to);
    document.getElementById(`jobs-tab-${to}`)?.focus();
  };
  return (
    <div className="jobs-tabs" role="tablist" aria-label={t("jobs.title")} onKeyDown={onKey}>
      {TABS.map((k) => (
        <button
          key={k}
          type="button"
          role="tab"
          id={`jobs-tab-${k}`}
          aria-controls="jobs-panel"
          aria-selected={k === p.tab}
          tabIndex={k === p.tab ? 0 : -1}
          className={k === p.tab ? "on" : undefined}
          onClick={() => p.pick(k)}
        >
          {t(`jobs.tab.${k}`)}
          {k === "queue" && p.needs && p.tab !== k && (
            <span className="jobs-tab-needs">{t("jobs.needsYou")}</span>
          )}
        </button>
      ))}
    </div>
  );
}

function Queue({ c }: { c: Ctx }) {
  const { t } = useTranslation();
  const { data } = c;
  const waiting = data.jobs.filter((j) => j.state === "queued");
  const running = data.jobs.filter((j) => j.state !== "queued");
  return (
    <>
      <Gauges d={data} />
      <NeedsYou c={c} />
      <Services c={c} />
      {data.manager.up && !data.manager.protected && (
        <div className="dim jobs-note">{t("jobs.unprotected")}</div>
      )}
      <Section title={t("jobs.running")} count={running.length}>
        {running.map((j) => (
          <RunningJob key={j.num} j={j} c={c} />
        ))}
        {!running.length && <div className="dim jobs-none">{t("jobs.noneRunning")}</div>}
      </Section>
      <Section
        title={t("jobs.waiting")}
        count={waiting.length}
        actions={
          <>
            {waiting.some((j) => j.placed) && (
              <button
                className="btn tiny"
                disabled={c.busy}
                title={t("jobs.automaticOrderTitle")}
                onClick={() => c.act(() => api.jobsAutomaticOrder(c.target))}
              >
                {t("jobs.automaticOrder")}
              </button>
            )}
            <button
              className="btn tiny"
              disabled={c.busy}
              title={t(data.held_all ? "jobs.releaseAllTitle" : "jobs.holdAllTitle")}
              onClick={() => c.act(() => api.holdAllJobs(c.target, !data.held_all))}
            >
              {t(data.held_all ? "jobs.releaseAll" : "jobs.holdAll")}
            </button>
          </>
        }
      >
        {data.held_all && <div className="jobs-held-all">{t("jobs.allHeld")}</div>}
        <Line waiting={waiting} c={c} />
        {!waiting.length && <div className="dim jobs-none">{t("jobs.noneWaiting")}</div>}
      </Section>
      {data.ended.length > 0 && (
        <Section title={t("jobs.ended")}>
          {data.ended.map((j) => (
            <EndedJob key={j.num} j={j} c={c} />
          ))}
        </Section>
      )}
    </>
  );
}

function Section(p: { title: string; count?: number; actions?: ReactNode; children: ReactNode }) {
  return (
    <section className="jobs-section">
      <div className="jobs-section-head">
        <h3>
          {p.title}
          {p.count ? <span className="tree-badge">{p.count}</span> : null}
        </h3>
        <div className="jobs-actions">{p.actions}</div>
      </div>
      {p.children}
    </section>
  );
}

// ---------- the machine ----------

interface Part {
  /** Also its colour, which follows what it is, not where it stands. */
  key: "held" | "asked" | "owed" | "outside" | "reserve" | "free";
  n: number;
}

/**
 * A bar of all there is, split into who has it. What is owed is free now, but
 * running jobs may still grow into it, so it isn't given to anyone else.
 */
function memoryParts(total: number, free: number, held: number, owed: number, reserve: number) {
  const unowed = Math.max(0, free - owed);
  const kept = Math.min(reserve, unowed);
  const parts: Part[] = [
    { key: "held", n: held },
    { key: "owed", n: Math.min(owed, free) },
    { key: "outside", n: Math.max(0, total - free - held) },
    { key: "reserve", n: kept },
    { key: "free", n: unowed - kept },
  ];
  return parts;
}

function Gauges({ d }: { d: HostJobs }) {
  const { t } = useTranslation();
  const h = d.host;
  const sum = (f: (j: HostJob) => number | null) => d.jobs.reduce((n, j) => n + (f(j) ?? 0), 0);
  const gpu = (g: JobGpu) =>
    memoryParts(
      g.total,
      g.free,
      sum((j) => (j.gpu === g.uuid ? j.held_vram : 0)),
      g.owed,
      h.vram_reserve,
    );
  return (
    <div className="jobs-gauges">
      <Gauge
        label={t("jobs.ram")}
        total={h.ram_total}
        parts={memoryParts(h.ram_total, h.ram_free, sum((j) => j.held_ram), h.ram_owed, h.ram_reserve)}
        show={formatSize}
      />
      {h.gpus.map((g) => (
        <Gauge
          key={g.uuid}
          label={t("jobs.gpuMemory")}
          hint={g.name}
          total={g.total}
          parts={gpu(g)}
          show={formatSize}
        />
      ))}
      <Gauge
        label={t("jobs.cpus")}
        total={h.cpus}
        parts={[
          { key: "asked", n: Math.min(h.cpus_asked, h.cpus) },
          { key: "free", n: Math.max(0, h.cpus - h.cpus_asked) },
        ]}
        show={String}
      />
    </div>
  );
}

function Gauge(p: {
  label: string;
  hint?: string;
  total: number;
  parts: Part[];
  show: (n: number) => string;
}) {
  const { t } = useTranslation();
  const parts = p.parts.filter((x) => x.n > 0 || x.key === "free");
  const words = (x: Part) => `${p.show(x.n)} ${t(`jobs.part.${x.key}`)}`;
  return (
    <div className="jobs-gauge">
      <div className="jobs-gauge-head">
        <span>
          {p.label} {p.hint && <span className="dim">{p.hint}</span>}
        </span>
        <span className="dim">{t("jobs.ofTotal", { total: p.show(p.total) })}</span>
      </div>
      <div className="jobs-bar" role="img" aria-label={parts.map(words).join(", ")}>
        {parts.map((x) => (
          <span
            key={x.key}
            className={`jobs-part ${x.key}`}
            style={{ flexGrow: x.n / (p.total || 1) }}
            title={words(x)}
          />
        ))}
      </div>
      <div className="jobs-legend">
        {parts.map((x) => (
          <span key={x.key} title={t(`jobs.partTitle.${x.key}`)}>
            <i className={`jobs-swatch ${x.key}`} />
            {words(x)}
          </span>
        ))}
      </div>
    </div>
  );
}

// ---------- what waits for the user ----------

function NeedsYou({ c }: { c: Ctx }) {
  const { t } = useTranslation();
  const { needs, jobs } = c.data;
  if (!needs.length) return null;
  return (
    <section className="jobs-needs">
      <h3>{t("jobs.needsYou")}</h3>
      {needs.map((n) => {
        if (n.kind === "manager") {
          return (
            <div key="manager">
              {t("jobs.managerDown")} <code>{RESTART_MANAGER}</code>
            </div>
          );
        }
        if (n.kind === "stuck") return <StuckJobs key="stuck" c={c} />;
        const j = jobs.find((x) => x.num === n.num);
        if (!j) return null;
        const service = j.service ?? "";
        if (n.kind === "allow") {
          return <div key={`a${j.num}`}>{t("jobs.allow", { job: title(j), service })}</div>;
        }
        if (n.kind === "client") {
          // The other question is about the same thing.
          if (needs.some((x) => x.kind === "review" && x.num === j.num)) return null;
          return (
            <div key={`c${j.num}`}>
              <div>
                {t("jobs.clientGone", { job: title(j), service, count: j.prompts?.unseen ?? 0 })}
              </div>
              <div className="jobs-actions">
                <button className="btn tiny danger" disabled={c.busy} onClick={() => c.open(j.num, "stop")}>
                  {t("jobs.stop")}
                </button>
              </div>
              <JobPanel j={j} c={c} />
            </div>
          );
        }
        if (n.kind === "outside") {
          return <div key={`o${j.num}`}>{t("jobs.outside", { job: title(j) })}</div>;
        }
        return (
          <div key={`r${j.num}`}>
            <div>{t("jobs.unanswered", { job: title(j) })}</div>
            <div className="dim jobs-review">{j.review?.text}</div>
            <div className="jobs-actions">
              <button className="btn tiny" disabled={c.busy} onClick={() => c.open(j.num, "keep")}>
                {t("jobs.keep")}
              </button>
              <button className="btn tiny danger" disabled={c.busy} onClick={() => c.open(j.num, "stop")}>
                {t("jobs.stop")}
              </button>
            </div>
            <JobPanel j={j} c={c} />
          </div>
        );
      })}
    </section>
  );
}

/**
 * Every running job waits for memory that another one holds. What each choice
 * does was worked out by the daemon, and it holds for this stuck state only.
 */
function StuckJobs({ c }: { c: Ctx }) {
  const { t } = useTranslation();
  const { stuck, jobs } = c.data;
  if (!stuck) return null;
  return (
    <div className="jobs-stuck">
      <div>
        {t("jobs.stuck")}{" "}
        {stuck.acts_in_ms != null && t("jobs.stuckActs", { time: span(stuck.acts_in_ms) })}
      </div>
      {stuck.ways.map((w) => {
        const j = jobs.find((x) => x.num === w.num);
        const other = jobs.find((x) => x.num === w.other);
        return j && other && <WayOut key={w.num} w={w} j={j} other={other} n={stuck.n} c={c} />;
      })}
    </div>
  );
}

function WayOut(p: { w: JobWay; j: HostJob; other: HostJob; n: number; c: Ctx }) {
  const { t } = useTranslation();
  const { w, j, other, n, c } = p;
  const cost = t(j.resumable ? "jobs.costResumes" : j.rerun ? "jobs.costReruns" : "jobs.costLost", {
    time: j.ran_for,
  });
  return (
    <div className="jobs-job" data-way={j.num}>
      <JobHead j={j} c={c}>
        {t("jobs.runningFor", { time: j.ran_for })}
      </JobHead>
      <div className="dim">
        {t("jobs.heldAndAsked", { held: formatSize(j.held_ram ?? 0), asked: formatSize(j.ram) })}
        {w.picked && ` · ${t("jobs.picked")}`}
      </div>
      {c.panel?.num === j.num && c.panel.kind === "way" ? (
        <div className="jobs-panel">
          <div>
            {t(w.other_to > (other.held_ram ?? 0) ? "jobs.stopFrees" : "jobs.stopFreesTooLittle", {
              size: formatSize(w.frees),
              other: title(other),
              to: formatSize(w.other_to),
            })}{" "}
            {cost}
          </div>
          <div className="jobs-actions">
            <button
              className="btn tiny danger"
              disabled={c.busy}
              onClick={() => c.act(() => api.resolveStuckJobs(c.target, n, j.num))}
            >
              {t("jobs.stop")}
            </button>
            <Back c={c} />
          </div>
        </div>
      ) : (
        <div className="jobs-actions">
          <button className="btn tiny danger" disabled={c.busy} onClick={() => c.open(j.num, "way")}>
            {t("jobs.stopThis", { size: formatSize(w.frees) })}
          </button>
          {w.reserve != null && (
            <button
              className="btn tiny"
              disabled={c.busy}
              title={t("jobs.giveReserveTitle")}
              onClick={() => c.act(() => api.extendJob(c.target, j.num, { ram: w.reserve!, stuck: n }))}
            >
              {t("jobs.giveReserve", { size: formatSize(w.reserve) })}
            </button>
          )}
        </div>
      )}
    </div>
  );
}

// ---------- shared services ----------

function Services({ c }: { c: Ctx }) {
  const { t } = useTranslation();
  const { services, services_error } = c.data;
  if (!services.length && !services_error) return null;
  return (
    <Section title={t("jobs.services")}>
      {services_error && <div className="error">{t("jobs.servicesError", { error: services_error })}</div>}
      {services.map((s) => (
        <Service key={s.name} s={s} c={c} />
      ))}
    </Section>
  );
}

const FREE_LEAST = 1 << 30;

function Service({ s, c }: { s: JobService; c: Ctx }) {
  const { t } = useTranslation();
  const inside = t("jobs.inService", { running: s.running, waiting: s.waiting });
  const holder = c.data.jobs.find((j) => j.num === s.job);
  const busy = s.job != null || s.outside;
  const doing = s.restarting
    ? t("jobs.serviceRestarting")
    : !s.up
      ? t("jobs.serviceDown", { unit: s.unit })
      : holder
        ? t("jobs.serviceJob", { job: title(holder), inside })
        : s.problem
          ? t("jobs.serviceSilent", { problem: s.problem })
          : s.outside
            ? t("jobs.serviceOutside", { inside })
            : t("jobs.serviceFree");
  const holds = [`${formatSize(s.held_ram)} ${t("jobs.ram")}`];
  if (s.held_vram) holds.push(`${formatSize(s.held_vram)} ${t("jobs.gpuMemory")}`);
  return (
    <div className="jobs-job" data-service={s.name}>
      <div className="jobs-head">
        <span className="jobs-title">{s.name}</span>
        <span className="dim">{doing}</span>
      </div>
      {s.up && (
        <div className="jobs-foot">
          <span className="dim">{t("jobs.serviceHolds", { what: holds.join(", ") })}</span>
          <div className="jobs-actions">
            {!busy && !s.restarting && s.held_ram + s.held_vram >= FREE_LEAST && (
              <button
                className="btn tiny"
                disabled={c.busy}
                title={t("jobs.freeServiceTitle")}
                onClick={() => c.act(() => api.freeJobService(c.target, s.name))}
              >
                {t("jobs.freeService")}
              </button>
            )}
            <button
              className="btn tiny danger"
              disabled={c.busy || s.restarting}
              onClick={() => c.open(s.name, "stop")}
            >
              {t("jobs.restart")}
            </button>
          </div>
        </div>
      )}
      {!s.up && !s.restarting && (
        <div className="jobs-foot">
          <div className="jobs-actions">
            <button
              className="btn tiny"
              disabled={c.busy}
              title={t("jobs.startServiceTitle")}
              onClick={() => c.act(() => api.startJobService(c.target, s.name))}
            >
              {t("jobs.startService")}
            </button>
          </div>
        </div>
      )}
      {s.up && c.panel?.num === s.name && (
        <div className="jobs-panel">
          <div>{busy ? t("jobs.restartBusy", { inside }) : t("jobs.restartIdle")}</div>
          <div className="jobs-actions">
            <button
              className="btn tiny danger"
              disabled={c.busy}
              onClick={() => c.act(() => api.restartJobService(c.target, s.name, busy))}
            >
              {t(busy ? "jobs.restartAnyway" : "jobs.restart")}
            </button>
            <Back c={c} />
          </div>
        </div>
      )}
    </div>
  );
}

// ---------- jobs ----------

/** `41 train-lora`, or its command when it has no name. */
function title(j: HostJob): string {
  const cmd = j.command.join(" ");
  return `${j.num} ${j.name ?? (cmd.length > 60 ? cmd.slice(0, 60) + "…" : cmd)}`;
}

function JobHead({ j, c, children }: { j: HostJob; c: Ctx; children?: ReactNode }) {
  const { t } = useTranslation();
  const go = c.sessionOf(j);
  return (
    <div className="jobs-head">
      <span className="jobs-title" title={[j.command.join(" "), j.cwd].join("\n")}>
        {title(j)}
      </span>
      {go ? (
        <button className="jobs-owner" title={t("jobs.openSession")} onClick={go}>
          {j.owner}
        </button>
      ) : (
        <span className="dim">{j.owner}</span>
      )}
      <span className="jobs-when">{children}</span>
    </div>
  );
}

function RunningJob({ j, c }: { j: HostJob; c: Ctx }) {
  const { t } = useTranslation();
  const starting = j.state === "starting";
  // Then its buttons are under "Needs you".
  const asked = c.data.needs.some((n) => (n.kind === "review" || n.kind === "client") && n.num === j.num);
  const steady = !starting && !j.stopping;
  const inService = !!j.service && !j.maintenance;
  const byUser = j.paused?.by === "user";
  return (
    <div className="jobs-job" data-job={j.num}>
      <JobHead j={j} c={c}>
        {j.stopping
          ? t(j.stop?.again ? "jobs.stoppingAgain" : "jobs.stopping")
          : starting
            ? t("jobs.starting")
            : t("jobs.runningFor", { time: j.ran_for })}
      </JobHead>
      {j.why && <div className="dim">{j.why}</div>}
      {j.paused && !j.stopping && (
        <div className="jobs-paused">
          {t(byUser ? "jobs.pausedByYou" : "jobs.pausedForRoom", { time: j.paused.for })}
        </div>
      )}
      <Uses
        what={t("jobs.ram")}
        held={j.held_ram ?? 0}
        asked={j.ram}
        most={j.ceiling}
        service={inService ? j.service : null}
      />
      {(j.vram > 0 || j.exclusive) && (
        <Uses
          what={t("jobs.gpuMemory")}
          held={j.held_vram ?? 0}
          asked={j.vram}
          most={j.vram}
          service={inService ? j.service : null}
        />
      )}
      <div className="jobs-foot">
        <span className="dim">
          {t("jobs.cpusAsked", { count: j.cpus })}
          {j.exclusive && ` · ${t("jobs.gpuAlone")}`}
          {j.review
            ? ` · ${t(j.review.for_user ? "jobs.reviewUnanswered" : "jobs.reviewOpen")}`
            : j.ttl_left_ms != null && ` · ${t(j.session ? "jobs.askedIn" : "jobs.youAskedIn", { time: span(j.ttl_left_ms) })}`}
          {j.kept > 0 && ` · ${t("jobs.kept", { count: j.kept })}`}
          <History j={j} />
          {j.prompts &&
            ` · ${t("jobs.prompts", { service: j.service, done: j.prompts.done, there: j.prompts.there })}`}
          {!!j.prompts?.failed && ` · ${t("jobs.promptsFailed", { count: j.prompts.failed })}`}
          {j.service && j.maintenance && ` · ${t("jobs.maintains", { service: j.service })}`}
        </span>
        {!asked && (
          <div className="jobs-actions">
            {steady && !inService && (byUser || !j.paused) && (
              <button
                className="btn tiny"
                disabled={c.busy}
                title={t(byUser ? "jobs.resumeTitle" : "jobs.pauseTitle")}
                onClick={() => c.act(() => api.pauseJob(c.target, j.num, !byUser))}
              >
                {t(byUser ? "jobs.resume" : "jobs.pause")}
              </button>
            )}
            {steady && (
              <button className="btn tiny" disabled={c.busy} onClick={() => c.open(j.num, "extend")}>
                {t("jobs.extend")}
              </button>
            )}
            {steady && (
              <button className="btn tiny" disabled={c.busy} onClick={() => c.open(j.num, "keep")}>
                {t("jobs.keep")}
              </button>
            )}
            <button className="btn tiny danger" disabled={c.busy} onClick={() => c.open(j.num, "stop")}>
              {t("jobs.stop")}
            </button>
          </div>
        )}
      </div>
      {!asked && <JobPanel j={j} c={c} />}
    </div>
  );
}

/** What a job went through before: other starts, and what it saved. */
function History({ j }: { j: HostJob }) {
  const { t } = useTranslation();
  // The one it is in, or waits for.
  const start = j.attempt + (j.state === "queued" ? 1 : 0);
  return (
    <>
      {start > 1 && ` · ${t("jobs.attempt", { n: start })}`}
      {j.saved_ago_ms != null && ` · ${t("jobs.saved", { time: span(j.saved_ago_ms) })}`}
    </>
  );
}

/**
 * What a job holds, against what it reserved (the mark) and may reach. With a
 * `service`, all of it is held there and nothing is killed for it.
 */
function Uses(p: { what: string; held: number; asked: number; most: number; service: string | null }) {
  const { t } = useTranslation();
  const pct = (n: number) => `${Math.min(100, (n / (p.most || 1)) * 100)}%`;
  const text = t("jobs.holds", { held: formatSize(p.held), asked: formatSize(p.asked), what: p.what });
  const hint = p.service
    ? t("jobs.heldByService", { service: p.service })
    : t("jobs.killedPast", { size: formatSize(p.most) });
  return (
    <div className="jobs-uses" title={hint}>
      <div className="jobs-uses-bar" aria-hidden="true">
        <span style={{ width: pct(p.held) }} />
        {p.most > p.asked && <i style={{ left: pct(p.asked) }} />}
      </div>
      <span>{text}</span>
    </div>
  );
}

const DRAG = "application/x-asm-job";

/** The waiting jobs in the order they will be looked at. */
function Line({ waiting, c }: { waiting: HostJob[]; c: Ctx }) {
  // Where a dragged job would land: before the job at this index.
  const [over, setOver] = useState<number | null>(null);
  const move = (num: number, place: number) => c.act(() => api.moveJob(c.target, num, place));
  const drop = (e: DragEvent, i: number) => {
    e.preventDefault();
    setOver(null);
    const num = Number(e.dataTransfer.getData(DRAG));
    const from = waiting.findIndex((j) => j.num === num);
    // Taking it out moves everything behind it up by one.
    const to = from < i ? i - 1 : i;
    if (from >= 0 && from !== to) move(num, to + 1);
  };
  return (
    <div className="jobs-line" onDragLeave={() => setOver(null)}>
      {waiting.map((j, i) => (
        <div
          key={j.num}
          className={"jobs-job" + (over === i ? " drop-before" : over === i + 1 ? " drop-after" : "")}
          data-job={j.num}
          onDragOver={(e) => {
            if (!e.dataTransfer.types.includes(DRAG)) return;
            e.preventDefault();
            const box = e.currentTarget.getBoundingClientRect();
            setOver(e.clientY > box.top + box.height / 2 ? i + 1 : i);
          }}
          onDrop={(e) => drop(e, over ?? i)}
        >
          <WaitingJob j={j} last={i === waiting.length - 1} place={i + 1} move={move} c={c} />
        </div>
      ))}
    </div>
  );
}

function WaitingJob(p: {
  j: HostJob;
  place: number;
  last: boolean;
  move: (num: number, place: number) => void;
  c: Ctx;
}) {
  const { t } = useTranslation();
  const { j, c, place } = p;
  const asks = [`${formatSize(j.ram)} ${t("jobs.ram")}`];
  if (j.vram) asks.push(`${formatSize(j.vram)} ${t("jobs.gpuMemory")}`);
  if (j.exclusive) asks.push(t("jobs.gpuAlone"));
  asks.push(t("jobs.cpusAsked", { count: j.cpus }));
  const arrow = (to: number, sign: string, label: string, off: boolean) => (
    <button
      className="btn tiny"
      disabled={c.busy || off}
      aria-label={label}
      title={label}
      onClick={() => p.move(j.num, to)}
    >
      {sign}
    </button>
  );
  const priority = (n: number) => c.act(() => api.setJobPriority(c.target, j.num, n));
  return (
    <>
      <JobHead j={j} c={c}>
        {t("jobs.waitingFor", { time: j.waited })}
        <span
          className="jobs-grip"
          draggable={!c.busy}
          title={t("jobs.drag")}
          onDragStart={(e) => {
            e.dataTransfer.setData(DRAG, String(j.num));
            e.dataTransfer.effectAllowed = "move";
          }}
        >
          {SIGN.grip}
        </span>
      </JobHead>
      {j.why && <div className="dim">{j.why}</div>}
      <div className="dim">
        {t("jobs.asks", { what: asks.join(", ") })}
        {j.service && ` · ${t(j.maintenance ? "jobs.maintains" : "jobs.uses", { service: j.service })}`}
        {j.placed && ` · ${t("jobs.placed")}`}
        <History j={j} />
      </div>
      {j.waits && <div className="jobs-waits">{t("jobs.waitsFor", { place, why: j.waits.text })}</div>}
      <div className="jobs-foot">
        <div className="jobs-actions">
          {arrow(place - 1, SIGN.up, t("jobs.up"), place === 1)}
          {arrow(place + 1, SIGN.down, t("jobs.down"), p.last)}
          {arrow(1, SIGN.front, t("jobs.front"), place === 1 && j.placed)}
          <span className="jobs-priority" title={t("jobs.priorityTitle")}>
            {t("jobs.priority")}
            <button
              className="btn tiny"
              disabled={c.busy}
              aria-label={t("jobs.lower")}
              onClick={() => priority(j.priority - 1)}
            >
              {SIGN.less}
            </button>
            <b>{j.priority}</b>
            <button
              className="btn tiny"
              disabled={c.busy}
              aria-label={t("jobs.raise")}
              onClick={() => priority(j.priority + 1)}
            >
              {SIGN.more}
            </button>
          </span>
        </div>
        <div className="jobs-actions">
          <button className="btn tiny" disabled={c.busy} onClick={() => c.open(j.num, "start")}>
            {t("jobs.startNow")}
          </button>
          <button
            className="btn tiny"
            disabled={c.busy}
            onClick={() => c.act(() => api.holdJob(c.target, j.num, !j.held))}
          >
            {t(j.held ? "jobs.release" : "jobs.hold")}
          </button>
          <button className="btn tiny danger" disabled={c.busy} onClick={() => c.open(j.num, "stop")}>
            {t("jobs.cancel")}
          </button>
        </div>
      </div>
      <JobPanel j={j} c={c} />
    </>
  );
}

function EndedJob({ j, c }: { j: HostJob; c: Ctx }) {
  const { t } = useTranslation();
  const state = j.state as "done" | "failed" | "cancelled" | "killed" | "stopped";
  return (
    <div className="jobs-job ended" data-job={j.num}>
      <JobHead j={j} c={c}>
        <span className={`jobs-state ${state}`}>{t(`jobs.state.${state}`)}</span>
        {j.ended_at != null && ` ${relTime(j.ended_at)}`}
      </JobHead>
      <div className="dim">
        {[j.ran_for && t("jobs.ran", { time: j.ran_for }), j.reason, j.report]
          .filter(Boolean)
          .join(" · ")}
      </div>
    </div>
  );
}

// ---------- before it is done ----------

function JobPanel({ j, c }: { j: HostJob; c: Ctx }) {
  if (c.panel?.num !== j.num) return null;
  if (c.panel.kind === "start") return <StartPanel j={j} c={c} />;
  if (c.panel.kind === "keep") return <KeepPanel j={j} c={c} />;
  if (c.panel.kind === "extend") return <ExtendPanel j={j} c={c} />;
  // Shown where the choice is, among the jobs that all wait.
  if (c.panel.kind === "way") return null;
  return <StopPanel j={j} c={c} />;
}

function Back({ c }: { c: Ctx }) {
  const { t } = useTranslation();
  return (
    <button className="btn tiny" onClick={c.close}>
      {t("jobs.back")}
    </button>
  );
}

/** What it costs, asked now. The daemon works it out again when it starts. */
function StartPanel({ j, c }: { j: HostJob; c: Ctx }) {
  const { t } = useTranslation();
  const { data, error } = useQuery({
    queryKey: ["jobs-could-start", c.target.baseUrl, j.num],
    queryFn: () => api.couldStartJob(c.target, j.num),
    retry: false,
    gcTime: 0,
    refetchInterval: 3000,
  });
  const text = error
    ? (error as Error).message
    : !data
      ? t("jobs.checking")
      : !data.fits
        ? data.why
        : data.from_reserve
          ? t("jobs.startReserve", { taken: data.from_reserve })
          : t("jobs.startFits");
  return (
    <div className="jobs-panel">
      <div>{text}</div>
      <div className="jobs-actions">
        {data?.fits && (
          <button
            className="btn tiny primary"
            disabled={c.busy}
            onClick={() => c.act(() => api.startJob(c.target, j.num))}
          >
            {t("jobs.startNow")}
          </button>
        )}
        <Back c={c} />
      </div>
    </div>
  );
}

function StopPanel({ j, c }: { j: HostJob; c: Ctx }) {
  const { t } = useTranslation();
  const runs = j.state === "running";
  const stop = (how: { now?: boolean; requeue?: boolean }) =>
    c.act(() => api.cancelJob(c.target, j.num, how));
  // Once the command has ended, there is nothing left to run again.
  const again = runs && !j.stopping && j.main_exited_at == null;
  return (
    <div className="jobs-panel">
      <div>
        {!runs ? t("jobs.cancelAsk") : t(j.saves ? "jobs.stopAskSaves" : "jobs.stopAsk", { time: j.ran_for })}
      </div>
      {again && (
        <div className="dim">{t(j.resumable ? "jobs.stopAgainResumes" : "jobs.stopAgainStartsOver")}</div>
      )}
      <div className="jobs-actions">
        {again && (
          <button className="btn tiny" disabled={c.busy} onClick={() => stop({ requeue: true })}>
            {t("jobs.stopAgain")}
          </button>
        )}
        {!j.stopping && (
          <button className="btn tiny danger" disabled={c.busy} onClick={() => stop({})}>
            {t(runs ? "jobs.stop" : "jobs.takeOut")}
          </button>
        )}
        {runs && (
          <button
            className="btn tiny danger"
            disabled={c.busy}
            title={t("jobs.stopNowTitle")}
            onClick={() => stop({ now: true })}
          >
            {t("jobs.stopNow")}
          </button>
        )}
        <Back c={c} />
      </div>
    </div>
  );
}

const HOUR = 3_600_000;
const GB = 1 << 30;

/** Another TTL, and a smaller reservation if the user gives one. */
function KeepPanel({ j, c }: { j: HostJob; c: Ctx }) {
  const { t } = useTranslation();
  const choices = [0.5, 1, 2, 6, 12]
    .map((h) => h * HOUR)
    .filter((ms) => ms >= c.data.ttl_min_ms && ms <= c.data.ttl_max_ms);
  const [ttl, setTtl] = useState(choices.includes(2 * HOUR) ? 2 * HOUR : choices[0]);
  const [ram, setRam] = useState("");
  const gb = Number(ram);
  const bad = ram.trim() !== "" && !(gb > 0);
  return (
    <form
      className="jobs-panel"
      onSubmit={(e) => {
        e.preventDefault();
        if (bad) return;
        const body = { ttl_ms: ttl, ...(ram.trim() ? { ram: Math.round(gb * GB) } : {}) };
        c.act(() => api.keepJob(c.target, j.num, body));
      }}
    >
      <div className="jobs-fields">
        <label>
          {t("jobs.keepFor")}
          <select className="input" value={ttl} onChange={(e) => setTtl(Number(e.target.value))}>
            {choices.map((ms) => (
              <option key={ms} value={ms}>
                {span(ms)}
              </option>
            ))}
          </select>
        </label>
        <label>
          {t("jobs.keepRam")}
          <input
            className="input"
            inputMode="decimal"
            value={ram}
            placeholder={(j.ram / GB).toFixed(1).replace(/\.0$/, "")}
            onChange={(e) => setRam(e.target.value)}
          />
        </label>
      </div>
      <div className="jobs-actions">
        <button className="btn tiny primary" type="submit" disabled={c.busy || bad}>
          {t("jobs.keep")}
        </button>
        <Back c={c} />
      </div>
    </form>
  );
}

/** More than it asked for, up to what is kept back. */
function ExtendPanel({ j, c }: { j: HostJob; c: Ctx }) {
  const { t } = useTranslation();
  const [ram, setRam] = useState("2");
  const [vram, setVram] = useState("");
  const [moreRam, moreVram] = [Number(ram), Number(vram)];
  const ok = moreRam >= 0 && moreVram >= 0 && moreRam + moreVram > 0;
  const field = (label: string, value: string, set: (v: string) => void) => (
    <label>
      {label}
      <input className="input" inputMode="decimal" value={value} onChange={(e) => set(e.target.value)} />
    </label>
  );
  return (
    <form
      className="jobs-panel"
      onSubmit={(e) => {
        e.preventDefault();
        if (!ok) return;
        const more = { ram: Math.round(moreRam * GB), vram: Math.round(moreVram * GB) };
        c.act(() => api.extendJob(c.target, j.num, more));
      }}
    >
      <div>{t("jobs.extendAsk")}</div>
      <div className="jobs-fields">
        {field(t("jobs.moreRam"), ram, setRam)}
        {j.gpu && field(t("jobs.moreVram"), vram, setVram)}
      </div>
      <div className="jobs-actions">
        <button className="btn tiny primary" type="submit" disabled={c.busy || !ok}>
          {t("jobs.extendDo")}
        </button>
        <Back c={c} />
      </div>
    </form>
  );
}

/** `45 min`, `1 h 30 min`, as the daemon writes it. */
function span(ms: number): string {
  const min = Math.max(1, Math.round(ms / 60_000));
  const [h, m] = [Math.floor(min / 60), min % 60];
  return [h && `${h} h`, (m || !h) && `${m} min`].filter(Boolean).join(" ");
}

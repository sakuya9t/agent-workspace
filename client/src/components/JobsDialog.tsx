import { DragEvent, ReactNode, useEffect, useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { api, HostJob, HostJobs, JobGpu } from "../api";
import { DaemonConn, daemonLabel, Target, targetOf, useConnStore } from "../connectionStore";
import { formatSize } from "../format";
import { relTime } from "../i18n/time";
import { useUiStore } from "../store";
import { jobsQueryKey } from "../useDaemonEvents";
import { useDaemonStates } from "../useDaemons";

/**
 * The Jobs view: what a host's job queue runs, what waits and why, and the
 * user's say over it (docs/job-queue.md → The Jobs view). The queue decides by
 * rule; everything here overrules it, and the session that owns a job is told.
 */
export function JobsDialog() {
  const daemonId = useUiStore((s) => s.jobsDaemonId);
  const daemon = useConnStore((s) => s.daemons.find((d) => d.id === daemonId));
  if (!daemon) return null;
  return <JobsView key={daemon.id} daemon={daemon} />;
}

// The same in every language.
const RESTART_MANAGER = "sudo systemctl start user@$(id -u).service";
const SIGN = { up: "↑", down: "↓", front: "⤒", less: "−", more: "+", grip: "⠿" };

/** A panel opened under one job, before something that can't be taken back. */
type Panel = "start" | "stop" | "keep";
interface Ctx {
  target: Target;
  data: HostJobs;
  busy: boolean;
  act: (run: () => Promise<unknown>) => void;
  panel: { num: number; kind: Panel } | null;
  open: (num: number, kind: Panel) => void;
  close: () => void;
  /** Opens the owning session, when this page can show it. */
  sessionOf: (j: HostJob) => (() => void) | null;
}

function JobsView({ daemon }: { daemon: DaemonConn }) {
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

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => e.key === "Escape" && close(null);
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [close]);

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
    <div className="modal-backdrop" onClick={() => close(null)}>
      <div
        className="modal jobs-modal"
        role="dialog"
        aria-label={t("jobs.title")}
        onClick={(e) => e.stopPropagation()}
      >
        <div className="modal-title">
          <span>
            {t("jobs.title")} <span className="dim">· {daemonLabel(daemon)}</span>
          </span>
          <button className="btn tiny" onClick={() => close(null)}>
            {t("common.close")}
          </button>
        </div>
        <div className="jobs-body">
          {isLoading && <div className="dim">{t("jobs.loading")}</div>}
          {error && <div className="error">{(error as Error).message}</div>}
          {action.error && (
            <div className="error" role="alert">
              {(action.error as Error).message}
            </div>
          )}
          {ctx && <Queue c={ctx} />}
        </div>
      </div>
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
        const j = jobs.find((x) => x.num === n.num);
        if (!j) return null;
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
  const asked = c.data.needs.some((n) => n.kind === "review" && n.num === j.num);
  return (
    <div className="jobs-job" data-job={j.num}>
      <JobHead j={j} c={c}>
        {j.stopping
          ? t("jobs.stopping")
          : starting
            ? t("jobs.starting")
            : t("jobs.runningFor", { time: j.ran_for })}
      </JobHead>
      {j.why && <div className="dim">{j.why}</div>}
      <Uses what={t("jobs.ram")} held={j.held_ram ?? 0} asked={j.ram} most={j.ceiling} />
      {(j.vram > 0 || j.exclusive) && (
        <Uses what={t("jobs.gpuMemory")} held={j.held_vram ?? 0} asked={j.vram} most={j.vram} />
      )}
      <div className="jobs-foot">
        <span className="dim">
          {t("jobs.cpusAsked", { count: j.cpus })}
          {j.exclusive && ` · ${t("jobs.gpuAlone")}`}
          {j.review
            ? ` · ${t(j.review.for_user ? "jobs.reviewUnanswered" : "jobs.reviewOpen")}`
            : j.ttl_left_ms != null && ` · ${t(j.session ? "jobs.askedIn" : "jobs.youAskedIn", { time: span(j.ttl_left_ms) })}`}
          {j.kept > 0 && ` · ${t("jobs.kept", { count: j.kept })}`}
        </span>
        {!asked && (
          <div className="jobs-actions">
            {!starting && !j.stopping && (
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

/** What a job holds, against what it reserved (the mark) and may reach. */
function Uses(p: { what: string; held: number; asked: number; most: number }) {
  const { t } = useTranslation();
  const pct = (n: number) => `${Math.min(100, (n / (p.most || 1)) * 100)}%`;
  const text = t("jobs.holds", { held: formatSize(p.held), asked: formatSize(p.asked), what: p.what });
  return (
    <div className="jobs-uses" title={t("jobs.killedPast", { size: formatSize(p.most) })}>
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
        {j.placed && ` · ${t("jobs.placed")}`}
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
  const state = j.state as "done" | "failed" | "cancelled" | "killed";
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
  const stop = (now: boolean) => c.act(() => api.cancelJob(c.target, j.num, now));
  return (
    <div className="jobs-panel">
      <div>{runs ? t("jobs.stopAsk", { time: j.ran_for }) : t("jobs.cancelAsk")}</div>
      <div className="jobs-actions">
        {!j.stopping && (
          <button className="btn tiny danger" disabled={c.busy} onClick={() => stop(false)}>
            {t(runs ? "jobs.stop" : "jobs.takeOut")}
          </button>
        )}
        {runs && (
          <button
            className="btn tiny danger"
            disabled={c.busy}
            title={t("jobs.stopNowTitle")}
            onClick={() => stop(true)}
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

/** `45 min`, `1 h 30 min`, as the daemon writes it. */
function span(ms: number): string {
  const min = Math.max(1, Math.round(ms / 60_000));
  const [h, m] = [Math.floor(min / 60), min % 60];
  return [h && `${h} h`, (m || !h) && `${m} min`].filter(Boolean).join(" ");
}

import { KeyboardEvent, PointerEvent, useEffect, useRef, useState } from "react";
import { keepPreviousData, useQuery } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { api, JobShareHour, JobUse } from "../api";
import { Target } from "../connectionStore";

/** Days shown, and how many hours one point stands for. */
export const RANGES = [
  { days: 1, step: 1 },
  { days: 7, step: 6 },
  { days: 14, step: 12 },
  { days: 30, step: 24 },
] as const;
export type Range = (typeof RANGES)[number];

const HOUR = 3_600_000;
/** An hour that has only begun says little: jobs and the rest are measured at different times. */
const BEGUN = 5 * 60_000;
/** Core hours or GB hours below this say nothing about a share. */
const LEAST = 0.05;
/**
 * Nor do so few CPUs or GB on average, for a single point: what stands by in
 * the sessions holds a little all night, and would draw a share of 0 %.
 */
const QUIET: JobUse = { cpu: 0.1, ram: 0.5, vram: 0.1 };
const GUTTER = 34;
const TOP = 6;
const PARTS = ["queued", "outside"] as const;
const NOTHING = "–";

/** What went on in one stretch of time. `null`: nothing was counted. */
interface Point {
  from: Date;
  to: Date;
  /** On average: CPUs that were busy, or GB that were held. */
  queued: number | null;
  outside: number | null;
  /** In percent. */
  share: number | null;
}

/** The hours that a range covers, in steps of this place's clock: the last one is still going on. */
function stretches({ days, step }: Range, now: Date): Date[] {
  const n = (days * 24) / step;
  const at = (i: number) =>
    new Date(now.getFullYear(), now.getMonth(), now.getDate(), now.getHours() - (now.getHours() % step) - i * step);
  return Array.from({ length: n + 1 }, (_, i) => at(n - 1 - i));
}

function sum(hours: JobShareHour[], what: keyof JobUse, from: Date, to: Date, now: number): Point {
  const its = hours.filter((h) => h.at >= +from && h.at < +to && now - h.at >= BEGUN);
  const long = its.reduce((n, h) => n + Math.min(1, (now - h.at) / HOUR), 0);
  const used = (k: (typeof PARTS)[number]) => its.reduce((n, h) => n + h[k][what], 0);
  const [queued, outside] = [used("queued"), used("outside")];
  return {
    from,
    to,
    queued: long ? queued / long : null,
    outside: long ? outside / long : null,
    share: queued + outside >= LEAST ? (queued / (queued + outside)) * 100 : null,
  };
}

/** Half of the axis, a round number, so that twice of it holds `most`. */
function half(most: number): number {
  const least = Math.max(most, 0.2) / 2;
  const ten = 10 ** Math.floor(Math.log10(least));
  return ([1, 2, 2.5, 5].find((m) => m * ten >= least * 0.999) ?? 10) * ten;
}

/**
 * How the share of the queue and what is behind it went, for one of CPU, RAM and
 * GPU memory (docs/job-queue.md → The share of the queue). What is under the
 * pointer, or else the whole time, is read off the line above the plots.
 */
export function ShareOverTime(p: {
  id: string;
  target: Target;
  daemonId: string;
  what: keyof JobUse;
  range: Range;
  pick: (r: Range) => void;
}) {
  const { t, i18n } = useTranslation();
  const { data, error, isPlaceholderData, dataUpdatedAt } = useQuery({
    queryKey: ["jobs-share-hours", p.daemonId, p.range.days],
    queryFn: async () => {
      const range = p.range;
      const from = stretches(range, new Date())[0];
      return { range, ...(await api.jobsShareHours(p.target, +from)) };
    },
    retry: false,
    refetchInterval: 60_000,
    placeholderData: keepPreviousData,
  });
  const [at, setAt] = useState<number | null>(null);
  const [box, width] = useWidth();

  const range = data?.range ?? p.range;
  const now = dataUpdatedAt || Date.now();
  const edges = stretches(range, new Date(now));
  const points = edges.slice(0, -1).map((from, i) => {
    const q = sum(data?.hours ?? [], p.what, from, edges[i + 1], now);
    return (q.queued ?? 0) + (q.outside ?? 0) < QUIET[p.what] ? { ...q, share: null } : q;
  });
  const some = points.some((x) => x.queued !== null);
  const shown = at !== null && at < points.length ? points[at] : null;
  const read = shown ?? sum(data?.hours ?? [], p.what, edges[0], edges[edges.length - 1], now);

  const number = (n: number) =>
    new Intl.NumberFormat(i18n.language, { maximumFractionDigits: n < 10 ? 1 : 0 }).format(n);
  const time = (d: Date, o: Intl.DateTimeFormatOptions) => new Intl.DateTimeFormat(i18n.language, o).format(d);
  const DAY = { month: "short", day: "numeric" } as const;
  const CLOCK = { hour: "2-digit", minute: "2-digit", hourCycle: "h23" } as const;
  const when = shown
    ? range.step === 24
      ? time(shown.from, { weekday: "short", ...DAY })
      : `${time(shown.from, DAY)}, ${time(shown.from, CLOCK)}–${time(shown.to, CLOCK)}`
    : t("jobs.share.lastDays", { count: range.days });

  const last = points.length - 1;
  const x = (i: number) => GUTTER + (i / last) * (width - GUTTER - 6);
  const move = (e: PointerEvent<HTMLDivElement>) => {
    const left = e.currentTarget.getBoundingClientRect().left;
    const i = Math.round(((e.clientX - left - GUTTER) / (width - GUTTER - 6)) * last);
    setAt(Math.max(0, Math.min(last, i)));
  };
  const onKey = (e: KeyboardEvent) => {
    const to = { ArrowLeft: (at ?? last + 1) - 1, ArrowRight: (at ?? -1) + 1, Home: 0, End: last }[e.key];
    if (to === undefined) return;
    e.preventDefault();
    setAt(Math.max(0, Math.min(last, to)));
  };

  // Days begin at midnight. Of a single day, every six hours.
  const every = range.days === 1 ? 6 : 24;
  const marks = points.map((_, i) => i).filter((i) => edges[i].getHours() % every === 0);
  const skip = Math.max(1, Math.ceil(marks.length / Math.max(1, Math.floor((width - GUTTER) / 56))));
  const labels = marks
    .filter((_, i) => (marks.length - 1 - i) % skip === 0)
    .map((i) => ({ i, text: time(edges[i], edges[i].getHours() ? CLOCK : DAY) }));

  const top = half(Math.max(0, ...points.map((q) => Math.max(q.queued ?? 0, q.outside ?? 0))));
  const plot = { points, x, width, at };
  return (
    <div className="jobs-share-time" id={p.id}>
      <div className="jobs-share-ranges" role="group" aria-label={t("jobs.share.range")}>
        {RANGES.map((r) => (
          <button
            key={r.days}
            type="button"
            className={"btn tiny" + (r === p.range ? " on" : "")}
            aria-pressed={r === p.range}
            onClick={() => {
              setAt(null);
              p.pick(r);
            }}
          >
            {t("jobs.share.days", { n: r.days })}
          </button>
        ))}
      </div>
      {error && !data ? (
        // An older daemon has no such route; one that serves the client says 405.
        [404, 405].includes((error as { status?: number }).status ?? 0) ? (
          <div>{t("jobs.share.older")}</div>
        ) : (
          <div>
            {t("jobs.share.cannot")} <span className="dim">{(error as Error).message}</span>
          </div>
        )
      ) : !data ? (
        <div className="dim">{t("jobs.loading")}</div>
      ) : (
        <>
          <div className="jobs-share-read" aria-live="polite">
            <b>
              {read.share !== null
                ? `${Math.round(read.share)}%`
                : t(read.queued === null ? "jobs.share.uncounted" : "jobs.share.little")}
            </b>
            {PARTS.map((k) => (
              <span key={k}>
                <i className={`jobs-line-key ${k}`} />
                {read[k] === null ? NOTHING : t(`jobs.share.mean.${p.what}`, { n: number(read[k]) })} {t(`jobs.share.${k}`)}
              </span>
            ))}
            <span className="dim">{when}</span>
          </div>
          <div
            ref={box}
            className={"jobs-share-plots" + (isPlaceholderData ? " old" : "")}
            role="group"
            tabIndex={0}
            aria-label={t("jobs.share.plots", { what: t(`jobs.share.what.${p.what}`) })}
            onPointerDown={move}
            onPointerMove={move}
            // A finger that is lifted leaves too, and what it chose stays.
            onPointerLeave={(e) => e.pointerType === "mouse" && setAt(null)}
            onKeyDown={onKey}
            onBlur={() => setAt(null)}
          >
            {some && width > 0 && (
              <>
                <div className="dim">{t("jobs.share.shareAxis")}</div>
                <Plot {...plot} height={76} ticks={[0, 50, 100]} tick={(n) => `${n}%`} lines={{ share: "queued" }} />
                <div className="dim">{t(`jobs.share.meanAxis.${p.what}`)}</div>
                <Plot
                  {...plot}
                  height={96}
                  ticks={[0, top, 2 * top]}
                  tick={number}
                  lines={{ outside: "outside", queued: "queued" }}
                  labels={labels}
                />
              </>
            )}
            {!some && <div className="dim">{t("jobs.share.nothing")}</div>}
          </div>
          {data.first !== null && data.first >= +edges[1] && (
            <div className="dim">{t("jobs.share.since", { day: time(new Date(data.first), DAY) })}</div>
          )}
        </>
      )}
    </div>
  );
}

type Line = "queued" | "outside" | "share";

function Plot(p: {
  points: Point[];
  x: (i: number) => number;
  width: number;
  height: number;
  at: number | null;
  ticks: number[];
  tick: (n: number) => string;
  /** What is drawn, and in whose colour. */
  lines: Partial<Record<Line, "queued" | "outside">>;
  labels?: { i: number; text: string }[];
}) {
  const most = p.ticks[p.ticks.length - 1];
  const y = (n: number) => TOP + (1 - n / most) * (p.height - 2 * TOP);
  const lines = Object.entries(p.lines) as [Line, string][];
  return (
    <svg width={p.width} height={p.height + (p.labels ? 14 : 0)} aria-hidden="true">
      {p.ticks.map((n) => (
        <g key={n}>
          <line className="grid" x1={GUTTER} x2={p.width} y1={y(n)} y2={y(n)} />
          <text x={GUTTER - 6} y={y(n)} dy="0.32em" textAnchor="end">
            {p.tick(n)}
          </text>
        </g>
      ))}
      {p.labels?.map(({ i, text }) => (
        <text key={i} x={p.x(i)} y={p.height + 9} textAnchor={ends(p.x(i), p.width)}>
          {text}
        </text>
      ))}
      {p.at !== null && <line className="cross" x1={p.x(p.at)} x2={p.x(p.at)} y1={y(most)} y2={y(0)} />}
      {lines.map(([k, colour]) => {
        const runs = unbroken(p.points.map((q) => q[k]));
        return (
          <g key={k} className={colour}>
            {runs.map((run) =>
              run.length > 1 ? (
                <polyline key={run[0].i} points={run.map(({ i, n }) => `${p.x(i)},${y(n)}`).join(" ")} />
              ) : (
                <circle key={run[0].i} cx={p.x(run[0].i)} cy={y(run[0].n)} r={3} />
              ),
            )}
          </g>
        );
      })}
      {p.at !== null &&
        lines.map(([k, colour]) => {
          const n = p.points[p.at!]?.[k];
          return n === null || n === undefined ? null : (
            <g key={k} className={colour}>
              <circle className="ring" cx={p.x(p.at!)} cy={y(n)} r={4} />
            </g>
          );
        })}
    </svg>
  );
}

/** The stretches without a gap: where nothing was counted, there is no line. */
function unbroken(values: (number | null)[]): { i: number; n: number }[][] {
  const runs: { i: number; n: number }[][] = [];
  values.forEach((n, i) => {
    if (n === null) return;
    if (i > 0 && values[i - 1] !== null) runs[runs.length - 1].push({ i, n });
    else runs.push([{ i, n }]);
  });
  return runs;
}

const ends = (x: number, width: number) => (x > width - 24 ? "end" : x < GUTTER + 16 ? "start" : "middle");

function useWidth() {
  const box = useRef<HTMLDivElement | null>(null);
  const [width, setWidth] = useState(0);
  // The element comes with the data.
  useEffect(() => {
    const el = box.current;
    if (!el) return;
    const measure = () => setWidth(Math.floor(el.clientWidth));
    measure();
    const seen = new ResizeObserver(measure);
    seen.observe(el);
    return () => seen.disconnect();
  });
  return [box, width] as const;
}

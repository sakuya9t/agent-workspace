import { useQuery } from "@tanstack/react-query";
import { ReactNode, useState } from "react";
import { useTranslation } from "react-i18next";
import { api, JobUse } from "../api";
import { Target } from "../connectionStore";
import { Range, RANGES, ShareOverTime } from "./ShareOverTime";

type What = keyof JobUse;
const WHAT: What[] = ["cpu", "ram", "vram"];
/** What a part is decides its colour, as in the queue's own bars. */
const COLOUR = { queued: "held", outside: "outside" } as const;
const PARTS = ["queued", "outside"] as const;
/** Core hours or GB hours below this say nothing. */
const LEAST = 0.05;

interface Both {
  queued: JobUse;
  outside: JobUse;
}

const all = (b: Both, what: What) => b.queued[what] + b.outside[what];
/** In percent. `null`: nobody used any. */
const through = (b: Both, what: What) =>
  all(b, what) < LEAST ? null : Math.round((b.queued[what] / all(b, what)) * 100);

/**
 * How much of what agents' sessions use goes through the queue, and who goes past it
 * most (docs/job-queue.md → The share of the queue).
 */
export function JobShare(p: {
  target: Target;
  daemonId: string;
  sessionOf: (j: { session: string | null }) => (() => void) | null;
}) {
  const { t, i18n } = useTranslation();
  // One range for all that are open, so that they can be compared.
  const [range, setRange] = useState<Range>(RANGES[0]);
  const [open, setOpen] = useState<What[]>([]);
  const toggle = (w: What) => setOpen((o) => (o.includes(w) ? o.filter((x) => x !== w) : [...o, w]));
  const { data, error } = useQuery({
    queryKey: ["jobs-share", p.daemonId],
    queryFn: () => api.jobsShare(p.target),
    retry: false,
    refetchInterval: 30_000,
  });
  if (error) {
    return (
      <div>
        {t("jobs.share.cannot")} <span className="dim">{(error as Error).message}</span>
      </div>
    );
  }
  if (!data) return <div className="dim">{t("jobs.loading")}</div>;
  const amount = (n: number, what: What) =>
    t(`jobs.share.amount.${what}`, {
      n: new Intl.NumberFormat(i18n.language, { maximumFractionDigits: n < 10 ? 1 : 0 }).format(n),
    });
  const share = (b: Both, what: What) => {
    const n = through(b, what);
    return n === null ? t("jobs.share.none") : `${n}%`;
  };
  const total = (b: Both, what: What) => t("jobs.share.of", { all: amount(all(b, what), what) });
  const days = data.days.filter((d) => WHAT.some((w) => through(d, w) !== null)).reverse();
  const who = data.who.filter((w) => WHAT.some((x) => w.outside[x] >= LEAST));
  const heads = WHAT.map((w) => t(`jobs.share.what.${w}`));
  return (
    <>
      <section className="jobs-section">
        <h3>{t("jobs.share.title")}</h3>
        <div className="dim">{t("jobs.share.hint")}</div>
        {!data.counting && <div className="jobs-note">{t("jobs.share.notNow")}</div>}
      </section>
      <section className="jobs-gauges">
        {WHAT.map((w) => {
          const used = data.last_24h;
          const parts = PARTS.map((k) => ({
            k,
            n: used[k][w],
            says: `${amount(used[k][w], w)} ${t(`jobs.share.${k}`)}`,
          }));
          return (
            <div key={w} className="jobs-gauge jobs-share-now">
              <button
                type="button"
                className="jobs-gauge-head"
                aria-expanded={open.includes(w)}
                aria-controls={`jobs-share-${w}`}
                title={t("jobs.share.overTime")}
                onClick={() => toggle(w)}
              >
                <span>
                  <span className="chevron" aria-hidden="true">
                    {open.includes(w) ? "▾" : "▸"}
                  </span>
                  {t(`jobs.share.what.${w}`)} <b>{share(used, w)}</b>
                </span>
                {through(used, w) !== null && <span className="dim">{total(used, w)}</span>}
              </button>
              {/* The button above is the same for a keyboard. */}
              <div
                className="jobs-bar"
                role="img"
                aria-label={parts.map((x) => x.says).join(", ")}
                onClick={() => toggle(w)}
              >
                {through(used, w) === null ? (
                  <span className="jobs-part free" style={{ flexGrow: 1 }} />
                ) : (
                  parts
                    .filter((x) => x.n > 0)
                    .map((x) => (
                      <span
                        key={x.k}
                        className={`jobs-part ${COLOUR[x.k]}`}
                        style={{ flexGrow: x.n }}
                        title={x.says}
                      />
                    ))
                )}
              </div>
              {through(used, w) !== null && (
                <div className="jobs-legend">
                  {parts.map((x) => (
                    <span key={x.k}>
                      <i className={`jobs-swatch ${COLOUR[x.k]}`} />
                      {x.says}
                    </span>
                  ))}
                </div>
              )}
              {open.includes(w) && (
                <ShareOverTime
                  id={`jobs-share-${w}`}
                  target={p.target}
                  daemonId={p.daemonId}
                  what={w}
                  range={range}
                  pick={setRange}
                />
              )}
            </div>
          );
        })}
      </section>
      {days.length > 0 && (
        <Table title={t("jobs.share.byDay")} heads={heads}>
          {days.map((d) => (
            <tr key={d.day}>
              <th scope="row">{day(d.day, i18n.language)}</th>
              {WHAT.map((w) => {
                const n = through(d, w);
                return (
                  <td key={w} title={n === null ? undefined : `${share(d, w)} ${total(d, w)}`}>
                    {n === null ? (
                      <span className="dim">{t("jobs.share.none")}</span>
                    ) : (
                      <>
                        {share(d, w)} <span className="dim jobs-share-of">{total(d, w)}</span>
                        <span className="jobs-uses-bar">
                          <span style={{ width: `${n}%` }} />
                        </span>
                      </>
                    )}
                  </td>
                );
              })}
            </tr>
          ))}
        </Table>
      )}
      {who.length > 0 && (
        <Table title={t("jobs.share.who")} heads={heads}>
          {who.map((w) => {
            const go = p.sessionOf(w);
            return (
              <tr key={w.session ?? w.label}>
                <th scope="row">
                  {go ? (
                    <button className="jobs-owner" title={t("jobs.openSession")} onClick={go}>
                      {w.label}
                    </button>
                  ) : (
                    w.label
                  )}
                </th>
                {WHAT.map((x) => (
                  <td key={x}>{w.outside[x] >= LEAST && amount(w.outside[x], x)}</td>
                ))}
              </tr>
            );
          })}
        </Table>
      )}
    </>
  );
}

function Table(p: { title: string; heads: string[]; children: ReactNode }) {
  return (
    <section className="jobs-section">
      <h3>{p.title}</h3>
      <table className="jobs-share-table">
        <thead>
          <tr>
            <td />
            {p.heads.map((h) => (
              <th key={h} scope="col">
                {h}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>{p.children}</tbody>
      </table>
    </section>
  );
}

/** A day of the host's calendar, `2026-12-28`, whatever the time zone here. */
function day(iso: string, language: string) {
  const at = new Date(`${iso}T12:00:00Z`);
  return new Intl.DateTimeFormat(language, { weekday: "short", month: "short", day: "numeric", timeZone: "UTC" }).format(at);
}

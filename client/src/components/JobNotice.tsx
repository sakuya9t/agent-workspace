import { useTranslation } from "react-i18next";
import { daemonLabel, useConnStore } from "../connectionStore";
import { useUiStore } from "../store";
import { askText, putOff, useJobAsks } from "../useJobAsks";
import { JobsIcon } from "./icons";

/**
 * Says so when a job queue waits for the user, wherever they are in the app:
 * until they answer, or put it off. The marks on the session's row and on the
 * Jobs button stay until it is settled.
 */
export function JobNotice() {
  const { t } = useTranslation();
  const asks = useJobAsks();
  const daemons = useConnStore((s) => s.daemons);
  // There it is the first thing on the page.
  const open = useUiStore((s) => s.jobsDaemonId);
  const show = useUiStore((s) => s.setJobsDaemon);
  const hosts = daemons
    .map((d) => ({ d, asks: asks.filter((a) => a.daemonId === d.id) }))
    .filter((h) => h.asks.length && h.d.id !== open);
  if (!hosts.length) return null;
  return (
    <div className="job-notices">
      {hosts.map(({ d, asks }) => (
        <div className="job-notice" role="alert" key={d.id}>
          <div className="job-notice-head">
            <JobsIcon />
            {t("jobs.notice.title")}
            <span className="dim">· {daemonLabel(d)}</span>
          </div>
          {asks.map((a) => (
            <div key={a.key}>{askText(t, a)}</div>
          ))}
          <div className="jobs-actions">
            <button type="button" className="btn tiny" onClick={() => putOff(asks)}>
              {t("jobs.notice.later")}
            </button>
            <button type="button" className="btn tiny primary" onClick={() => show(d.id)}>
              {t("jobs.notice.show")}
            </button>
          </div>
        </div>
      ))}
    </div>
  );
}

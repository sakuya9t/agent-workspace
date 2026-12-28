import { useTranslation } from "react-i18next";
import { useUiStore } from "../store";
import { useEventsStore } from "../useDaemonEvents";
import { formatSize } from "../format";
import { askText, useSessionAsk } from "../useJobAsks";
import { JobsIcon, ServersIcon, SlidersIcon } from "./icons";

// The two host-level actions, as the same icon-only buttons wherever they
// appear (desktop top bar, session list header on both shells). The label is
// each button's accessible name and shows as a tip on hover / keyboard focus.

/** Opens the Connections dialog (daemons and relays). */
export function ManageButton() {
  const { t } = useTranslation();
  const setShowConnection = useUiStore((s) => s.setShowConnection);
  return (
    <button
      type="button"
      className="tip-icon-btn manage-btn"
      onClick={() => setShowConnection(true)}
      aria-label={t("app.manage")}
      data-tip={t("app.manage")}
    >
      <ServersIcon />
    </button>
  );
}

/** Opens the startup-settings (Config) dialog. */
export function ConfigButton() {
  const { t } = useTranslation();
  const setShowConfig = useUiStore((s) => s.setShowConfig);
  return (
    <button
      type="button"
      className="tip-icon-btn config-btn"
      onClick={() => setShowConfig(true)}
      aria-label={t("app.config")}
      data-tip={t("app.config")}
    >
      <SlidersIcon />
    </button>
  );
}

/**
 * Opens one host's job queue, from its row in the session list. Shows how many
 * jobs it has, and a mark when something there waits for the user. Absent for
 * a host without a queue.
 */
export function JobsButton({ daemonId }: { daemonId: string }) {
  const { t } = useTranslation();
  const open = useUiStore((s) => s.setJobsDaemon);
  const jobs = useEventsStore((s) => s.jobs[daemonId]);
  if (!jobs) return null;
  const { running, waiting, needs } = jobs;
  const label =
    t("jobs.button", { running, waiting }) + (needs ? ` · ${t("jobs.needsCount", { count: needs })}` : "");
  return (
    <button
      type="button"
      className={"tree-add jobs-btn" + (needs ? " needs" : "")}
      onClick={(e) => {
        e.stopPropagation();
        open(daemonId);
      }}
      aria-label={label}
      title={label}
    >
      <JobsIcon />
      {running + waiting > 0 && <span>{running + waiting}</span>}
    </button>
  );
}

/**
 * What a session has in its host's job queue, on its row. Opens the queue.
 * Absent for a session without jobs, and where another daemon keeps the queue:
 * that one's changes don't reach this host's events.
 */
export function SessionJobsBadge({ daemonId, sessionId }: { daemonId: string; sessionId: string }) {
  const { t } = useTranslation();
  const open = useUiStore((s) => s.setJobsDaemon);
  const jobs = useEventsStore((s) => s.jobs[daemonId]?.sessions[sessionId]);
  const ask = useSessionAsk(daemonId, sessionId);
  if (!jobs) return null;
  const { running, paused, waiting } = jobs;
  // What holds the session up comes first.
  const state = ask ? "needs" : paused ? "paused" : running ? "running" : "queued";
  const title = [
    ask && askText(t, ask),
    running && t("jobs.badgeRunning", { count: running, size: formatSize(jobs.ram) }),
    paused && t("jobs.badgePaused", { count: paused }),
    waiting && t("jobs.badgeWaiting", { count: waiting, size: formatSize(jobs.ram_asked) }),
  ];
  return (
    <button
      type="button"
      className={"job-chip " + state}
      onClick={(e) => {
        e.stopPropagation();
        open(daemonId);
      }}
      title={title.filter(Boolean).join(" · ")}
    >
      <JobsIcon />
      {t(`jobs.badge.${state}`, { size: formatSize(running ? jobs.ram : jobs.ram_asked) })}
    </button>
  );
}

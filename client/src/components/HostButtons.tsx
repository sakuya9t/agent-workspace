import { useTranslation } from "react-i18next";
import { useUiStore } from "../store";
import { useEventsStore } from "../useDaemonEvents";
import { formatSize } from "../format";
import { askText, useJobQueues, useSessionAsk } from "../useJobAsks";
import { JobsIcon, ServersIcon, SlidersIcon } from "./icons";

// The host-level actions, as the same icon-only buttons wherever they appear
// (desktop top bar, session list header on both shells). The label is each
// button's accessible name and shows as a tip on hover / keyboard focus.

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
 * Opens the job queues, on the host that needs the user, or else the one that
 * was looked at last. Shows how many jobs all hosts have together, and a mark
 * when something in one waits for the user. Absent while no host has a queue.
 */
export function JobsButton() {
  const { t } = useTranslation();
  const open = useUiStore((s) => s.setJobsDaemon);
  const last = useUiStore((s) => s.lastJobsDaemonId);
  const queues = useJobQueues();
  if (!queues.length) return null;
  const sum = (of: "running" | "waiting" | "needs") => queues.reduce((n, q) => n + q.jobs[of], 0);
  const [running, waiting, needs] = [sum("running"), sum("waiting"), sum("needs")];
  const label =
    t("jobs.button", { running, waiting }) + (needs ? ` · ${t("jobs.needsCount", { count: needs })}` : "");
  const first = queues.find((q) => q.jobs.needs) ?? queues.find((q) => q.daemon.id === last) ?? queues[0];
  return (
    <button
      type="button"
      className={"tip-icon-btn jobs-btn" + (needs ? " needs" : "")}
      onClick={() => open(first.daemon.id)}
      aria-label={label}
      data-tip={label}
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

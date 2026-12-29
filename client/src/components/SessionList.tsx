import { useEffect, useState } from "react";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { api, Session, SessionStatus, AttentionState, Workspace } from "../api";
import { DaemonConn, daemonLabel, Target, targetOf, useConnStore } from "../connectionStore";
import { useUiStore } from "../store";
import { triggerDownload } from "../download";
import { useIsPhone } from "../useIsPhone";
import { askText, useSessionAsk } from "../useJobAsks";
import { ConfigButton, JobsButton, ManageButton, SessionJobsBadge } from "./HostButtons";
import { HostSignIn } from "./HostSignIn";
import { DaemonBundle, DaemonState, useDaemonPlugins, useDaemonStates } from "../useDaemons";
import { daemonQueryKey } from "../useDaemonEvents";
import { ReorderList } from "./ReorderList";
import { canForkInto } from "./NewSessionDialog";
import { StopSessionDialog } from "./StopSessionDialog";
import { isBusy, isLive } from "../status";
import { relTime } from "../i18n/time";
import { attentionLabel, endedLabel, statusLabel } from "../i18n/labels";
import i18n from "../i18n";

const STATUS_COLOR: Record<SessionStatus, string> = {
  starting: "#e0af68",
  running: "#9ece6a",
  exited: "#565f89",
  failed: "#f7768e",
  stopped: "#565f89",
  archived: "#414868",
  indeterminate: "#ff9e64",
};

// Blocked (waiting on the user) is orange; error/failed (something went wrong)
// is red — the badge color alone should say which kind of attention it is.
const ATTENTION_COLOR: Partial<Record<AttentionState, string>> = {
  activity: "#7aa2f7",
  idle: "#565f89",
  likely_blocked: "#ff9e64",
  approval_needed: "#ff9e64",
  error: "#f7768e",
  failed: "#f7768e",
};

/**
 * What the session's agent is at. A quiet one is also blocked while the job
 * queue waits for the user's word on a job of it; what about is on the job chip.
 */
function AttentionBadge({ daemonId, s }: { daemonId: string; s: Session }) {
  const { t } = useTranslation();
  const ask = useSessionAsk(daemonId, s.id);
  const quiet = s.attention_state === "none" || s.attention_state === "idle";
  const state = ask && quiet && isLive(s.status) ? "likely_blocked" : s.attention_state;
  if (state === "none") return null;
  return (
    <span
      className="attn-badge"
      style={{ background: ATTENTION_COLOR[state] }}
      title={state !== s.attention_state && ask ? askText(t, ask) : undefined}
    >
      {attentionLabel(state)}
    </span>
  );
}

type MutArgs = { target: Target; id: string };

/** The session the stop dialog is confirming, plus how it was reached. */
type StopTarget = {
  daemonId: string;
  target: Target;
  session: Session;
  name: string;
  /** Sticky once the daemon has answered 409, even if the row looks idle. */
  forceRequired: boolean;
};

export function SessionList() {
  const { t } = useTranslation();
  const qc = useQueryClient();
  const active = useUiStore((s) => s.activeSession);
  const setActive = useUiStore((s) => s.setActive);
  const openNewSession = useUiStore((s) => s.openNewSession);
  const openNewWorkspace = useUiStore((s) => s.openNewWorkspace);
  const openBranchManager = useUiStore((s) => s.openBranchManager);
  const openFork = useUiStore((s) => s.openFork);
  // The desktop top bar carries its own config button; the phone header has no room.
  const isPhone = useIsPhone();
  const updateDaemon = useConnStore((s) => s.updateDaemon);
  const [historyOpen, setHistoryOpen] = useState(false);
  const [collapsed, setCollapsed] = useState<Set<string>>(new Set());
  const [stopTarget, setStopTarget] = useState<StopTarget | null>(null);

  const states = useDaemonStates();
  const pluginsByDaemon = useDaemonPlugins();

  const toggle = (id: string) =>
    setCollapsed((prev) => {
      const next = new Set(prev);
      next.has(id) ? next.delete(id) : next.add(id);
      return next;
    });
  const isOpen = (id: string) => !collapsed.has(id);
  const refresh = () => qc.invalidateQueries({ queryKey: ["daemon"] });

  const resume = useMutation({
    mutationFn: ({ target, ids }: { target: Target; ids: string[]; daemonId: string }) =>
      api.resumeIndeterminate(target, ids),
    onSuccess: ({ resumed, failed }) => {
      const errors = Object.entries(failed);
      if (errors.length) {
        const summary = t("sessionList.resumePartial", {
          resumed: resumed.length,
          failed: errors.length,
        });
        alert([summary, ...errors.map(([id, reason]) => id.slice(0, 8) + " — " + reason)].join("\n"));
      }
    },
    onError: (e) => alert(String(e)),
    onSettled: refresh,
  });

  // Stopping is confirmed in a dialog rather than a native `confirm()` because
  // a working/blocked session needs the force-stop checkbox (see
  // StopSessionDialog). The daemon guards the same rule, so a 409 here means the
  // row was stale — keep the dialog open and make it the force variant instead
  // of failing the click.
  const stop = useMutation({
    mutationFn: ({ target, id, force }: MutArgs & { force: boolean }) =>
      api.stopSession(target, id, force),
    onSuccess: () => {
      setStopTarget(null);
      refresh();
    },
    onError: (e) => {
      if ((e as { status?: number }).status === 409) {
        setStopTarget((prev) => (prev ? { ...prev, forceRequired: true } : prev));
      }
      refresh();
    },
  });
  // Archiving removes the session from history and deletes its branch. The click
  // is already confirmed; this second prompt is the escalation — the daemon
  // guards uncommitted/unmerged work with a 409, so name what would be lost and
  // retry with force only if the user still wants it gone.
  //
  // An `indeterminate` session (its holder died mid-run, outcome unknown) is
  // never archivable as-is — the daemon refuses, since its process might still
  // be running in the worktree. The user's confirm is the decision that it is
  // over, and stopping it is how the daemon records that, so stop first.
  const archive = useMutation({
    mutationFn: async ({ target, id, indeterminate }: MutArgs & { indeterminate: boolean }) => {
      if (indeterminate) await api.stopSession(target, id);
      try {
        return await api.archiveSession(target, id);
      } catch (e) {
        if ((e as { status?: number }).status === 409) {
          if (confirm(t("sessionList.confirmArchiveForce", { message: (e as Error).message }))) {
            return api.archiveSession(target, id, true);
          }
          return; // declined — leave it in history
        }
        throw e;
      }
    },
    onSuccess: refresh,
    onError: (e) => alert(String(e)),
  });
  // Save the full conversation to a file the browser downloads. The daemon
  // renders the agent's own transcript to Markdown and names the file (auth
  // headers ride the fetch), so we wrap the Blob in an object URL and click a
  // synthetic link. No delta — every save is the complete conversation. Not
  // offered for archived sessions (discarded).
  const save = useMutation({
    mutationFn: async ({ target, s }: { target: Target; s: Session }) => {
      const { blob, filename } = await api.sessionTranscript(target, s.id);
      triggerDownload(blob, filename ?? transcriptFilename(s));
    },
    onError: (e) =>
      alert(t("sessionList.saveError", { message: e instanceof Error ? e.message : String(e) })),
  });
  const regenerateTitle = useMutation({
    mutationFn: ({ target, id }: MutArgs) => api.regenerateSessionTitle(target, id),
    onSuccess: refresh,
    onError: (e) =>
      alert(
        t("sessionList.regenerateError", {
          message: e instanceof Error ? e.message : String(e),
        }),
      ),
  });
  const ack = useMutation({
    mutationFn: ({ target, id }: MutArgs) => api.ackAttention(target, id),
    onSuccess: refresh,
  });
  // The daemon keeps the order, so every client of it shows the same one. It is
  // shown here at once rather than after the next fetch.
  const move = useMutation({
    mutationFn: (m: { daemon: DaemonConn; id: string; before: string | null }) =>
      api.moveSession(targetOf(m.daemon), m.id, m.before),
    onMutate: async ({ daemon, id, before }) => {
      const queryKey = daemonQueryKey(daemon);
      await qc.cancelQueries({ queryKey });
      qc.setQueryData<DaemonBundle>(
        queryKey,
        (data) => data && { ...data, sessions: withMoved(data.sessions, id, before) },
      );
    },
    onError: (e) =>
      alert(
        // An older daemon has no such route; one that serves the client says 405.
        [404, 405].includes((e as { status?: number }).status ?? 0)
          ? t("sessionList.moveUnsupported")
          : t("sessionList.moveError", { message: e instanceof Error ? e.message : String(e) }),
      ),
    onSettled: refresh,
  });
  const removeWs = useMutation({
    mutationFn: ({ target, id }: MutArgs) => api.removeWorkspace(target, id),
    onSuccess: refresh,
    onError: (e) => alert(String(e)),
  });

  const select = (daemonId: string, target: Target, s: Session) => {
    const isMine = active?.daemonId === daemonId && active?.sessionId === s.id;
    // Single-attacher: opening a session another client holds takes it over,
    // disconnecting them — so confirm first.
    if (s.attached && !isMine && isLive(s.status)) {
      if (!confirm(t("sessionList.confirmTakeOver"))) {
        return;
      }
    }
    setActive({ daemonId, sessionId: s.id });
    if (s.attention_state !== "none") ack.mutate({ target, id: s.id });
  };

  // History aggregates finished sessions across all daemons: ended but not yet
  // archived. Archiving is the deliberate "throw this away" step — it drops the
  // session from history and deletes its branch, so archived sessions are hidden
  // here. Workspace names are resolved per daemon; a session whose workspace was
  // since removed (or an ad-hoc session) falls back to its working directory.
  const history: {
    daemon: DaemonState["daemon"];
    target: Target;
    s: Session;
    workspaceName?: string;
  }[] = [];
  for (const st of states) {
    if (!st.data) continue;
    const target = targetOf(st.daemon);
    const wsNames = new Map(st.data.workspaces.map((w) => [w.id, w.name]));
    for (const s of st.data.sessions) {
      if (!isLive(s.status) && s.status !== "archived")
        history.push({
          daemon: st.daemon,
          target,
          s,
          workspaceName: s.workspace_id ? wsNames.get(s.workspace_id) : undefined,
        });
    }
  }
  history.sort((a, b) => b.s.last_activity_at - a.s.last_activity_at);

  // Re-read the session the stop dialog is open on from the latest poll: a
  // session that starts working *while* the dialog sits open must grow the
  // checkbox, not be stopped by the click the user already aimed at an idle row.
  const stopCurrent = stopTarget
    ? (states
        .find((st) => st.daemon.id === stopTarget.daemonId)
        ?.data?.sessions.find((x) => x.id === stopTarget.session.id) ??
      stopTarget.session)
    : null;

  const row = (
    daemonId: string,
    target: Target,
    s: Session,
    ctx?: { daemonLabel?: string; workspaceName?: string },
  ) => {
    const selected = active?.daemonId === daemonId && active?.sessionId === s.id;
    const name = sessionLabel(s, ctx?.workspaceName);
    const title = sessionTitle(s, ctx?.workspaceName);
    // Nothing to fork into if this host has no coding agent installed.
    const canFork = canForkInto(pluginsByDaemon[daemonId]);
    return (
      <div
        key={daemonId + ":" + s.id}
        className={
          "session-row" + (selected ? " active" : "") + (s.copilot_of ? " copilot-row" : "")
        }
        onClick={() => select(daemonId, target, s)}
      >
        <div className="session-main">
          <span
            className="status-dot"
            style={{ background: STATUS_COLOR[s.status] }}
            title={statusLabel(s.status)}
          />
          <span className="session-title" title={title}>
            {title}
          </span>
          <SessionInfo s={s} />
          {s.risky && (
            <span className="risk-badge" title={t("sessionList.riskTitle")}>
              {t("sessionList.riskBadge")}
            </span>
          )}
          {ctx?.daemonLabel && <span className="daemon-tag">{ctx.daemonLabel}</span>}
          {s.attached && !selected && isLive(s.status) && (
            <span
              className="attn-badge"
              style={{ background: "#565f89" }}
              title={t("sessionList.inUseTitle")}
            >
              {t("sessionList.inUse")}
            </span>
          )}
          <AttentionBadge daemonId={daemonId} s={s} />
        </div>
        <div className="session-sub">
          <span>
            {s.agent_plugin_id}
            {s.copilot_of && (
              <>
                {" "}
                <span className="copilot-chip" title={t("copilot.chipTitle")}>
                  {t("copilot.chip")}
                </span>
              </>
            )}
            {ctx?.workspaceName ? ` · ${ctx.workspaceName}` : ""}
          </span>
          <SessionJobsBadge daemonId={daemonId} sessionId={s.id} />
          {/* How long it has been in this state — "blocked 8m", not "8m since
              it last drew a frame". An old daemon sends no `state_since`, so
              fall back to the activity stamp it does send. */}
          <span className="dim" title={stateSinceTitle(s)}>
            {relTime(s.state_since ?? s.last_activity_at)}
          </span>
        </div>
        <div className="session-actions">
          {isLive(s.status) ? (
            <button
              className="icon-btn"
              title={
                isBusy(s.attention_state)
                  ? t("sessionList.stopBusyTitle")
                  : t("sessionList.stopTitle")
              }
              aria-label={t("sessionList.stopTitle")}
              onClick={(e) => {
                e.stopPropagation();
                stop.reset();
                setStopTarget({
                  daemonId,
                  target,
                  session: s,
                  name,
                  forceRequired: isBusy(s.attention_state),
                });
              }}
            >
              <span className="action-icon action-icon-stop" aria-hidden="true" />
            </button>
          ) : (
            <span className="ended-status" title={statusLabel(s.status)}>
              {endedLabel(s.status)}
              {s.exit_code !== null ? ` · ${s.exit_code}` : ""}
            </span>
          )}
          {/* Fork: continue this session's work in a new one, carrying its
              context. Offered for live and finished sessions alike — forking a
              finished session is how you pick work back up. An archived session
              has had its worktree and branch discarded, so there is no place left
              to fork into. Disabled when the host has no agent to fork into. */}
          {s.status !== "archived" && (
            <button
              className="icon-btn"
              title={
                canFork
                  ? t("sessionList.forkTitle")
                  : t("sessionList.forkUnavailableTitle")
              }
              aria-label={t("sessionList.forkTitle")}
              disabled={!canFork}
              onClick={(e) => {
                e.stopPropagation();
                openFork({
                  daemonId,
                  sessionId: s.id,
                  title,
                  agentPluginId: s.agent_plugin_id,
                  branch: s.branch ?? null,
                  live: isLive(s.status),
                  hasConversation: s.has_agent_conversation ?? false,
                });
              }}
            >
              <span className="action-icon action-icon-fork" aria-hidden="true" />
            </button>
          )}
          {/* Re-run the compact title generator against this exact session's
              conversation. It can take several seconds because a real installed
              coding agent writes the title headlessly. */}
          {s.status !== "archived" && (
            <button
              className="icon-btn"
              title={t("sessionList.regenerateTitle")}
              aria-label={t("sessionList.regenerateTitle")}
              disabled={
                regenerateTitle.isPending && regenerateTitle.variables?.id === s.id
              }
              onClick={(e) => {
                e.stopPropagation();
                regenerateTitle.mutate({ target, id: s.id });
              }}
            >
              <span
                className={
                  "action-icon action-icon-regenerate-title" +
                  (regenerateTitle.isPending && regenerateTitle.variables?.id === s.id
                    ? " is-pending"
                    : "")
                }
                aria-hidden="true"
              />
            </button>
          )}
          {/* Save works for any non-archived session (live or ended); archived
              sessions have been discarded, so there's nothing to save. */}
          {s.status !== "archived" && (
            <button
              className="icon-btn"
              title={t("sessionList.saveTitle")}
              aria-label={t("sessionList.saveTitle")}
              disabled={save.isPending && save.variables?.s.id === s.id}
              onClick={(e) => {
                e.stopPropagation();
                save.mutate({ target, s });
              }}
            >
              <span className="action-icon action-icon-save-transcript" aria-hidden="true" />
            </button>
          )}
          {!isLive(s.status) && s.status !== "archived" && (
            <button
              className="icon-btn"
              title={t("sessionList.archiveTitle")}
              aria-label={t("sessionList.archiveTitle")}
              onClick={(e) => {
                e.stopPropagation();
                const indeterminate = s.status === "indeterminate";
                const prompt = indeterminate
                  ? t("sessionList.confirmArchiveIndeterminate", { name })
                  : t("sessionList.confirmArchive", { name });
                if (confirm(prompt)) {
                  archive.mutate({ target, id: s.id, indeterminate });
                }
              }}
            >
              <span className="action-icon action-icon-archive" aria-hidden="true" />
            </button>
          )}
        </div>
      </div>
    );
  };

  const workspaceNode = (daemon: DaemonConn, w: Workspace, sessions: Session[]) => {
    const daemonId = daemon.id;
    const target = targetOf(daemon);
    const key = daemonId + ":ws:" + w.id;
    const open = isOpen(key);
    const missing = w.root_exists === false;
    return (
      <div key={key} className="tree-branch">
        <div className="tree-node lvl2" onClick={() => toggle(key)}>
          <span className="chevron">{open ? "▾" : "▸"}</span>
          <span className="tree-icon">{w.is_git ? "◆" : "▪"}</span>
          <span
            className="tree-label"
            title={
              missing ? t("sessionList.missingTitle", { path: w.root_path }) : w.root_path
            }
            style={missing ? { color: "#f7768e" } : undefined}
          >
            {w.name}
          </span>
          {missing ? (
            <span
              className="tree-sub"
              style={{ color: "#f7768e" }}
              title={t("sessionList.missingTitle", { path: w.root_path })}
            >
              {t("common.missing")}
            </span>
          ) : (
            <span className="tree-sub">
              {w.is_git ? t("common.git") : t("common.plain")}
            </span>
          )}
          <div className="tree-actions">
            {sessions.length > 0 && <span className="tree-badge">{sessions.length}</span>}
            {w.is_git && (
              <button
                className="info-btn"
                title={t("sessionList.branchesTitle")}
                onClick={(e) => {
                  e.stopPropagation();
                  openBranchManager(daemonId, w.id);
                }}
              />
            )}
            <button
              className="tree-add"
              title={t("sessionList.newSessionTitle")}
              onClick={(e) => {
                e.stopPropagation();
                openNewSession(daemonId, w.id);
              }}
            >
              +
            </button>
            <button
              className="tree-add"
              title={t("sessionList.removeWsTitle")}
              onClick={(e) => {
                e.stopPropagation();
                if (confirm(t("sessionList.confirmRemoveWorkspace", { name: w.name }))) {
                  removeWs.mutate({ target, id: w.id });
                }
              }}
            >
              ×
            </button>
          </div>
        </div>
        {open &&
          (sessions.length ? (
            <ReorderList
              className="tree-leaves"
              items={withCopilots(sessions).map((group) => ({
                id: group[0].id,
                node: group.map((s) => row(daemonId, target, s, { workspaceName: w.name })),
              }))}
              onMove={(id, before) => move.mutate({ daemon, id, before })}
            />
          ) : (
            <div className="tree-leaves">
              <div className="tree-empty">{t("sessionList.noActiveSessions")}</div>
            </div>
          ))}
      </div>
    );
  };

  const daemonNode = (st: DaemonState) => {
    const { daemon } = st;
    const connected = daemon.connected;
    const target = targetOf(daemon);
    const open = isOpen(daemon.id);
    // Ignore any stale cache while disconnected — a disconnected host shows no
    // sessions, just a "connect" affordance.
    const bundle = connected ? st.data : undefined;
    // Only treat a daemon as unreachable when we have NO cached data. A single
    // dropped poll keeps the last data, so the tree stays stable (no flicker).
    const unreachable = connected && Boolean(st.error) && !bundle;
    // It answered, and doesn't know this device (yet, or any more).
    const signIn = unreachable && (st.error as { status?: number }).status === 401;
    const active = bundle?.sessions.filter((s) => isLive(s.status)) ?? [];
    const wsIds = new Set((bundle?.workspaces ?? []).map((w) => w.id));
    const adhoc = active.filter((s) => !s.workspace_id || !wsIds.has(s.workspace_id));
    const adhocKey = daemon.id + ":adhoc";

    return (
      <div key={daemon.id} className={"tree-branch" + (connected ? "" : " disconnected")}>
        <div className="tree-node lvl0" onClick={() => toggle(daemon.id)}>
          <span className="chevron">{open ? "▾" : "▸"}</span>
          <span className="tree-icon">⬢</span>
          <span className="tree-label" title={daemonLabel(daemon)}>
            {daemonLabel(daemon)}
          </span>
          <span className="tree-sub">
            {!connected
              ? t("sessionList.disconnected")
              : bundle
                ? `${bundle.health.hostname} · ${bundle.health.platform}`
                : signIn
                  ? t("signIn.needed")
                  : unreachable
                    ? t("sessionList.unreachable")
                    : t("sessionList.connecting")}
          </span>
          <div className="tree-actions">
            {connected && bundle && <span className="tree-badge">{active.length}</span>}
            {connected && bundle && <JobsButton daemonId={daemon.id} />}
            {connected && (
              <button
                className="tree-add"
                title={t("sessionList.newWorkspaceTitle")}
                onClick={(e) => {
                  e.stopPropagation();
                  openNewWorkspace(daemon.id);
                }}
              >
                +
              </button>
            )}
            <button
              className="tree-add conn-toggle"
              title={
                connected
                  ? t("sessionList.disconnectTitle")
                  : t("sessionList.connectTitle")
              }
              aria-label={
                connected
                  ? t("sessionList.disconnectTitle")
                  : t("sessionList.connectTitle")
              }
              onClick={(e) => {
                e.stopPropagation();
                updateDaemon(daemon.id, { connected: !connected });
              }}
            >
              <span
                className={
                  "action-icon " +
                  (connected ? "action-icon-disconnect-daemon" : "action-icon-connect-daemon")
                }
                aria-hidden="true"
              />
            </button>
          </div>
        </div>

        {open && !connected && (
          <div className="tree-empty">{t("sessionList.disconnectedNotPolling")}</div>
        )}

        {open && unreachable && !signIn && (
          <div className="tree-empty error-line">
            {daemon.baseUrl || t("sessionList.local")} —{" "}
            {(st.error as Error)?.message ?? t("sessionList.unreachable")}
          </div>
        )}
        {open && signIn && <HostSignIn daemon={daemon} />}

        {open && connected && bundle && (
          <div className="tree-children">
            {bundle.workspaces.map((w) =>
              workspaceNode(
                daemon,
                w,
                active.filter((s) => s.workspace_id === w.id),
              ),
            )}
            {adhoc.length > 0 && (
              <div className="tree-branch">
                <div className="tree-node lvl2" onClick={() => toggle(adhocKey)}>
                  <span className="chevron">{isOpen(adhocKey) ? "▾" : "▸"}</span>
                  <span className="tree-icon">▫</span>
                  <span className="tree-label">{t("sessionList.adhoc")}</span>
                  <div className="tree-actions">
                    <span className="tree-badge">{adhoc.length}</span>
                  </div>
                </div>
                {isOpen(adhocKey) && (
                  <div className="tree-leaves">
                    {adhoc.map((s) => row(daemon.id, target, s))}
                  </div>
                )}
              </div>
            )}
            {bundle.workspaces.length === 0 && adhoc.length === 0 && (
              <div className="tree-empty">{t("sessionList.noActiveSessionsDot")}</div>
            )}
          </div>
        )}
      </div>
    );
  };

  return (
    <div className="panel sessions">
      <div className="panel-header">
        <span>{t("sessionList.sessionsHeader")}</span>
        <div className="header-actions">
          <ManageButton />
          {isPhone && <ConfigButton />}
          <button className="btn primary" onClick={() => openNewSession(null, null)}>
            {t("sessionList.newBtn")}
          </button>
        </div>
      </div>

      <div className="panel-body">
        <div className="tree">{states.map(daemonNode)}</div>
      </div>

      {history.length > 0 && (
        <div className={"history-section" + (historyOpen ? " open" : "")}>
          <div className="history-header" onClick={() => setHistoryOpen((v) => !v)}>
            <span className="chevron">{historyOpen ? "▾" : "▸"}</span>
            <span>{t("sessionList.historyHeader")}</span>
            <span className="history-count">{history.length}</span>
          </div>
          {historyOpen && (
            <div className="history-list">
              {states.map(({ daemon, data }) => {
                if (!daemon.connected || !data) return null;
                const ids = data.sessions.filter((s) => s.status === "indeterminate").map((s) => s.id);
                if (!ids.length) return null;
                const host = daemonLabel(daemon);
                const pending = resume.isPending && resume.variables.daemonId === daemon.id;
                return (
                  <div key={daemon.id} className="history-recovery">
                    <span className="tree-label" title={host}>{host}</span>
                    <button
                      className="btn"
                      disabled={resume.isPending}
                      onClick={() => {
                        if (confirm(t("sessionList.confirmResume", { host, count: ids.length }))) {
                          resume.mutate({ target: targetOf(daemon), ids, daemonId: daemon.id });
                        }
                      }}
                    >
                      {pending
                        ? t("sessionList.resuming")
                        : t("sessionList.resumeAll", { count: ids.length })}
                    </button>
                  </div>
                );
              })}
              {history.map(({ daemon, target, s, workspaceName }) =>
                row(daemon.id, target, s, { daemonLabel: daemonLabel(daemon), workspaceName }),
              )}
            </div>
          )}
        </div>
      )}

      {stopTarget && stopCurrent && (
        <StopSessionDialog
          name={stopTarget.name}
          busy={stopTarget.forceRequired || isBusy(stopCurrent.attention_state)}
          attention={stopCurrent.attention_state}
          pending={stop.isPending}
          error={stop.error ? String((stop.error as Error).message) : null}
          onCancel={() => {
            stop.reset();
            setStopTarget(null);
          }}
          onConfirm={(force) =>
            stop.mutate({ target: stopTarget.target, id: stopTarget.session.id, force })
          }
        />
      )}
    </div>
  );
}

/**
 * The session's info button: hover (pointer devices) or tap pops a small
 * fixed-position panel with the identifiers the row no longer shows — branch,
 * session uuid, directory. Fixed positioning because the list is a scroll
 * container that would clip an absolutely-positioned child; any outside click
 * or scroll dismisses it.
 */
function SessionInfo({ s }: { s: Session }) {
  const { t } = useTranslation();
  const [pos, setPos] = useState<{ top: number; left: number } | null>(null);
  // Hover previews (mouseleave closes); a click pins the panel open so its
  // contents can be selected and copied. Outside click/scroll always closes.
  const [pinned, setPinned] = useState(false);

  useEffect(() => {
    if (!pos) return;
    const close = () => {
      setPos(null);
      setPinned(false);
    };
    document.addEventListener("click", close);
    document.addEventListener("scroll", close, true);
    return () => {
      document.removeEventListener("click", close);
      document.removeEventListener("scroll", close, true);
    };
  }, [pos]);

  const openAt = (el: HTMLElement) => {
    const r = el.getBoundingClientRect();
    setPos({
      top: r.bottom + 6,
      left: Math.max(8, Math.min(r.left, window.innerWidth - 328)),
    });
  };

  return (
    <>
      <button
        className="info-btn"
        title={t("sessionList.infoTitle")}
        aria-label={t("sessionList.infoTitle")}
        onClick={(e) => {
          // Not a toggle: on touch the tap fires mouseenter first, and a toggle
          // would immediately close what the hover just opened.
          e.stopPropagation();
          openAt(e.currentTarget);
          setPinned(true);
        }}
        onMouseEnter={(e) => openAt(e.currentTarget)}
        onMouseLeave={() => {
          if (!pinned) setPos(null);
        }}
      />
      {pos && (
        <div className="info-pop" style={pos} onClick={(e) => e.stopPropagation()}>
          <div className="info-row">
            <span>{t("sessionList.infoBranch")}</span>
            <span className="mono">{s.branch ?? "—"}</span>
          </div>
          <div className="info-row">
            <span>{t("sessionList.infoId")}</span>
            <span className="mono">{s.id}</span>
          </div>
          <div className="info-row">
            <span>{t("sessionList.infoPath")}</span>
            <span className="mono">{s.working_directory}</span>
          </div>
        </div>
      )}
    </>
  );
}

/**
 * The sessions in list order, each with its copilots right after it: a copilot
 * shows under the session it reviews and moves along with it. One whose session
 * isn't in the list has its own place.
 */
function withCopilots(sessions: Session[]): Session[][] {
  const ids = new Set(sessions.map((s) => s.id));
  return sessions
    .filter((s) => !s.copilot_of || !ids.has(s.copilot_of))
    .map((s) => [s, ...sessions.filter((c) => c.copilot_of === s.id)]);
}

/** The list once the daemon has moved session `id` right before `before`. */
function withMoved(sessions: Session[], id: string, before: string | null): Session[] {
  const moved = sessions.filter((s) => s.id === id);
  const rest = sessions.filter((s) => s.id !== id);
  const at = before === null ? -1 : rest.findIndex((s) => s.id === before);
  return at < 0 ? [...rest, ...moved] : [...rest.slice(0, at), ...moved, ...rest.slice(at)];
}

function basename(p: string): string {
  const parts = p.split(/[/\\]/).filter(Boolean);
  return parts.length ? parts[parts.length - 1] : p;
}

/** The row's primary label: the agent's own title for the session, else the
 * workspace/directory naming the row showed before titles existed. */
function sessionTitle(s: Session, workspaceName?: string): string {
  return s.title ?? workspaceName ?? basename(s.working_directory);
}

/**
 * How a session is named in a confirm dialog: "claude · Fix the flaky test".
 * Rows carry no visible id, so the dialog has to echo back what the row
 * showed — otherwise a mis-click is confirmed just as readily as the intended
 * one.
 */
function sessionLabel(s: Session, workspaceName?: string): string {
  return `${s.agent_plugin_id} · ${sessionTitle(s, workspaceName)}`;
}

/**
 * Spells out what the row's relative time is counting, since "8m" alone can't
 * say whether that is eight minutes of being blocked or eight minutes since the
 * session was last touched. Names the state and gives the absolute moment.
 */
function stateSinceTitle(s: Session): string {
  const at = s.state_since ?? s.last_activity_at;
  const state = isLive(s.status)
    ? s.attention_state !== "none"
      ? attentionLabel(s.attention_state)
      : statusLabel(s.status)
    : endedLabel(s.status);
  return i18n.t("sessionList.stateSinceTitle", { state, since: absTime(at) });
}

function absTime(ms: number): string {
  try {
    return new Date(ms).toLocaleString();
  } catch {
    return "";
  }
}

/**
 * Fallback download filename, for a daemon that sent no `Content-Disposition`
 * (an older one). `.md` matches what current daemons serve.
 */
function transcriptFilename(s: Session): string {
  const agent = s.agent_plugin_id.replace(/[^A-Za-z0-9._-]/g, "_");
  return `session-${agent}-${s.id}.md`;
}


import { useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { api, Session } from "../api";
import { Target } from "../connectionStore";
import { attentionLabel, statusLabel } from "../i18n/labels";
import { isLive } from "../status";
import { useActiveSession } from "../useActiveSession";
import { useUiStore } from "../store";
import { COPILOT_AGENTS, copilotChoices } from "./NewSessionDialog";

interface Props {
  target: Target;
  session: Session;
  /** Open the workspace forum at this topic. */
  onOpenTopic: (threadId: number) => void;
}

/** `claude (74b9ace0)`: how the forum and the agents name a session. */
function agentLabel(s: Pick<Session, "id" | "agent_plugin_id">): string {
  return `${s.agent_plugin_id} (${s.id.slice(0, 8)})`;
}

/**
 * The session's copilot pair, under the forum button in the Details panel.
 *
 * - On a copilot: whose copilot it is, and its review topic.
 * - On a session with a copilot: the copilot, its state, and the topic.
 * - On a running agent session without one: start one.
 */
export function CopilotEntry({ target, session, onOpenTopic }: Props) {
  const { t } = useTranslation();
  const qc = useQueryClient();
  const { active, activeState } = useActiveSession();
  const setActive = useUiStore((s) => s.setActive);
  const sessions = activeState?.data?.sessions ?? [];
  const [agent, setAgent] = useState("");

  const offerable =
    !session.copilot_of &&
    isLive(session.status) &&
    COPILOT_AGENTS.includes(session.agent_plugin_id);
  const { data: plugins } = useQuery({
    queryKey: ["plugins", target.baseUrl],
    queryFn: () => api.listPlugins(target),
    enabled: offerable,
  });
  const choices = copilotChoices(plugins);
  const chosen = agent || choices[0]?.id || "";

  const start = useMutation({
    mutationFn: () => api.startCopilot(target, session.id, { agent_plugin_id: chosen }),
    onSuccess: () => qc.invalidateQueries({ queryKey: ["daemon"] }),
  });

  const open = (s: Session) => {
    if (active) setActive({ daemonId: active.daemonId, sessionId: s.id });
  };
  const topicButton = (threadId: number | null | undefined) =>
    threadId != null && (
      <button className="copilot-link" onClick={() => onOpenTopic(threadId)}>
        {t("copilot.reviews", { id: threadId })}
      </button>
    );

  if (session.copilot_of) {
    const main = sessions.find((s) => s.id === session.copilot_of);
    return (
      <div className="copilot-entry">
        <span className="copilot-chip">{t("copilot.chip")}</span>
        <span className="dim">{t("copilot.of")}</span>
        {main ? (
          <button className="copilot-link" onClick={() => open(main)}>
            {agentLabel(main)}
          </button>
        ) : (
          <span className="mono">{session.copilot_of.slice(0, 8)}</span>
        )}
        {topicButton(session.copilot_thread)}
      </div>
    );
  }

  // The latest copilot this session has had.
  const copilot = sessions
    .filter((s) => s.copilot_of === session.id)
    .sort((a, b) => b.created_at - a.created_at)[0];
  if (copilot && isLive(copilot.status)) {
    const state =
      copilot.attention_state !== "none"
        ? attentionLabel(copilot.attention_state)
        : statusLabel(copilot.status);
    return (
      <div className="copilot-entry">
        <span className="copilot-chip">{t("copilot.chip")}</span>
        <button className="copilot-link" onClick={() => open(copilot)}>
          {agentLabel(copilot)}
        </button>
        <span className="dim">· {state}</span>
        {topicButton(copilot.copilot_thread)}
      </div>
    );
  }

  if (!offerable || !choices.length) return null;
  return (
    <div className="copilot-entry">
      <span className="dim">{t("copilot.label")}</span>
      <select
        className="input copilot-select"
        value={chosen}
        onChange={(e) => setAgent(e.target.value)}
        aria-label={t("copilot.label")}
      >
        {choices.map((p) => (
          <option key={p.id} value={p.id}>
            {p.display_name}
          </option>
        ))}
      </select>
      <button
        className="btn tiny"
        disabled={!chosen || start.isPending}
        title={t("copilot.help")}
        onClick={() => start.mutate()}
      >
        {start.isPending ? t("copilot.starting") : t("copilot.start")}
      </button>
      {start.error && <div className="error copilot-error">{String(start.error)}</div>}
    </div>
  );
}

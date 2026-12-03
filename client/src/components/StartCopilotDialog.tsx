import { useState } from "react";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { api, type PluginInfo, type Session } from "../api";
import { Target } from "../connectionStore";
import { CopilotOptionToggles, effectiveOptions } from "./AgentOptionToggles";
import {
  DEFAULT_MODEL,
  launchModel,
  modelChoiceOk,
  ModelPicker,
  useAgentModels,
  type ModelChoice,
} from "./ModelPicker";

interface Props {
  target: Target;
  /** The running session the copilot will review. */
  session: Session;
  /** The agents on its host that can be a copilot (`copilotChoices`); not empty. */
  choices: PluginInfo[];
  onClose: () => void;
}

/**
 * Give a running session a copilot: the new-session dialog cut down to what a
 * copilot can choose, its agent, model and launch toggles (such as skipping
 * its permission prompts). It has no workspace or branch to pick: it works in
 * its session's directory, which it never owns.
 */
export function StartCopilotDialog({ target, session, choices, onClose }: Props) {
  const { t } = useTranslation();
  const qc = useQueryClient();
  const [agent, setAgent] = useState(choices[0]?.id ?? "");
  // The toggles the user changed; the rest are at their default.
  const [options, setOptions] = useState<Record<string, boolean>>({});
  const [model, setModel] = useState<ModelChoice>(DEFAULT_MODEL);
  const plugin = choices.find((p) => p.id === agent);
  const modelInfo = useAgentModels(target, agent, true);

  const start = useMutation({
    mutationFn: () =>
      api.startCopilot(target, session.id, {
        agent_plugin_id: agent,
        model: launchModel(model),
        options: effectiveOptions(plugin?.options, options),
      }),
    onSuccess: () => {
      qc.invalidateQueries({ queryKey: ["daemon"] });
      onClose();
    },
  });

  return (
    <div
      className="modal-backdrop"
      onMouseDown={(e) => {
        if (e.target === e.currentTarget && !start.isPending) onClose();
      }}
    >
      <div className="modal copilot-dialog" role="dialog" aria-label={t("copilot.dialogTitle")}>
        <div className="modal-title">
          {t("copilot.dialogTitle")}
          <span className="dim">
            {" "}
            · {session.agent_plugin_id} ({session.id.slice(0, 8)})
          </span>
        </div>

        <label className="form-label">{t("newSession.agentLabel")}</label>
        <select
          className="input copilot-select"
          value={agent}
          onChange={(e) => {
            // Toggles and models are per agent: a danger toggle never carries
            // over, and a Claude alias means nothing to Codex.
            setAgent(e.target.value);
            setOptions({});
            setModel(DEFAULT_MODEL);
          }}
        >
          {choices.map((p) => (
            <option key={p.id} value={p.id}>
              {p.display_name}
            </option>
          ))}
        </select>
        {plugin?.binary_path && <div className="dim small mono">{plugin.binary_path}</div>}

        <ModelPicker info={modelInfo} value={model} onChange={setModel} />

        <div className="dim small">{t("copilot.help")}</div>
        <CopilotOptionToggles plugin={plugin} values={options} onChange={setOptions} />

        {start.error && <div className="error">{String(start.error)}</div>}

        <div className="modal-actions">
          <button className="btn" disabled={start.isPending} onClick={onClose}>
            {t("common.cancel")}
          </button>
          <button
            className="btn primary"
            disabled={!agent || !modelChoiceOk(modelInfo, model) || start.isPending}
            onClick={() => start.mutate()}
          >
            {start.isPending ? t("copilot.starting") : t("copilot.start")}
          </button>
        </div>
      </div>
    </div>
  );
}

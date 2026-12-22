import { useQuery } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { api, type PluginModels } from "../api";
import { Target } from "../connectionStore";

/** Sentinel dropdown value that reveals the free-text model field. */
const CUSTOM_MODEL = "__custom__";

/**
 * A model choice for a launch. `pick`: "" = the agent's own default (no flag);
 * `CUSTOM_MODEL` = the id typed into `custom`; otherwise a listed model id.
 */
export interface ModelChoice {
  pick: string;
  custom: string;
}

export const DEFAULT_MODEL: ModelChoice = { pick: "", custom: "" };

/** An agent's models, and whether a newer list is still on its way. */
export interface AgentModels extends PluginModels {
  refreshing: boolean;
}

/**
 * An agent's models on `target`. Kept off the plugins list because it can be
 * slow (Codex queries its app-server; opencode shells out), so it is fetched
 * only for the agent in front of the user, and cached per agent.
 *
 * An agent that answers from a stored list (pi) is then asked to refresh it from
 * its providers. The stored list is usable meanwhile, and stays if that fails.
 */
export function useAgentModels(
  target: Target,
  agentId: string,
  enabled: boolean,
): AgentModels | undefined {
  const active = enabled && !!agentId;
  const { data: listed } = useQuery({
    queryKey: ["models", target.baseUrl, agentId],
    queryFn: () => api.listModels(target, agentId),
    enabled: active,
    staleTime: 5 * 60_000,
  });
  const { data: refreshed, isFetching } = useQuery({
    queryKey: ["models-refresh", target.baseUrl, agentId],
    queryFn: () => api.refreshModels(target, agentId),
    enabled: active && !!listed?.refreshable,
    // As long as the daemon itself counts a refresh as current.
    staleTime: 60_000,
    retry: false,
  });
  const data = refreshed ?? listed;
  return data && { ...data, refreshing: isFetching };
}

/** The model to launch with; `undefined` launches on the agent's own default. */
export function launchModel(choice: ModelChoice): string | undefined {
  return (choice.pick === CUSTOM_MODEL ? choice.custom : choice.pick).trim() || undefined;
}

/** Whether the choice can be launched: picking "Custom…" needs an id typed. */
export function modelChoiceOk(info: PluginModels | undefined, choice: ModelChoice): boolean {
  return !info?.supported || choice.pick !== CUSTOM_MODEL || choice.custom.trim().length > 0;
}

interface Props {
  info: AgentModels | undefined;
  value: ModelChoice;
  onChange: (choice: ModelChoice) => void;
}

/**
 * The Model dropdown of a launch dialog: the agent's default (named when it is
 * known), its listed models, and "Custom…" for an id typed by hand. Nothing for
 * an agent that takes no model.
 */
export function ModelPicker({ info, value, onChange }: Props) {
  const { t } = useTranslation();
  if (!info?.supported) return null;
  // A refresh can drop the model already picked. Keep showing it: it is still
  // what would launch, and a <select> without its value displays another one.
  const dropped =
    value.pick !== "" &&
    value.pick !== CUSTOM_MODEL &&
    !info.models.some((m) => m.id === value.pick);
  return (
    <>
      <label className="form-label">{t("newSession.modelLabel")}</label>
      <select
        className="input"
        value={value.pick}
        onChange={(e) => onChange({ ...value, pick: e.target.value })}
      >
        <option value="">
          {info.default
            ? t("newSession.modelDefaultNamed", { model: info.default })
            : t("newSession.modelDefault")}
        </option>
        {info.models.map((m) => (
          <option key={m.id} value={m.id}>
            {m.label}
          </option>
        ))}
        {dropped && <option value={value.pick}>{value.pick}</option>}
        <option value={CUSTOM_MODEL}>{t("newSession.modelCustom")}</option>
      </select>
      {info.refreshable && (
        // Keeps its line when done, so the buttons below don't move under a click.
        <div className="model-refreshing dim" role="status">
          {info.refreshing && t("newSession.modelsRefreshing")}
        </div>
      )}
      {value.pick === CUSTOM_MODEL && (
        <input
          className="input mono"
          placeholder={t("newSession.modelCustomPlaceholder")}
          value={value.custom}
          onChange={(e) => onChange({ ...value, custom: e.target.value })}
        />
      )}
    </>
  );
}

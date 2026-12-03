import { useTranslation } from "react-i18next";
import type { AgentOption, PluginInfo } from "../api";

interface Props {
  options: AgentOption[] | undefined;
  /** The toggles the user changed, keyed by option key; the rest are at their default. */
  values: Record<string, boolean>;
  onChange: (values: Record<string, boolean>) => void;
}

/**
 * An agent's launch toggles (`AgentPlugin::options`), such as skipping its
 * permission prompts. Used for a new session's agent, and for its copilot's.
 */
export function AgentOptionToggles({ options, values, onChange }: Props) {
  const { t } = useTranslation();
  return (
    <>
      {options?.map((o) => (
        <label
          key={o.key}
          className={"checkbox" + (o.danger ? " danger" : "")}
          title={o.description}
        >
          <input
            type="checkbox"
            checked={values[o.key] ?? o.default}
            onChange={(e) => onChange({ ...values, [o.key]: e.target.checked })}
          />
          <span>{o.label}</span>
          {o.danger && <span className="danger-tag">{t("newSession.dangerous")}</span>}
        </label>
      ))}
    </>
  );
}

/** Every toggle as it will be sent: the user's choice, or the option's default. */
export function effectiveOptions(
  options: AgentOption[] | undefined,
  values: Record<string, boolean>,
): Record<string, boolean> {
  const out: Record<string, boolean> = {};
  for (const o of options ?? []) out[o.key] = values[o.key] ?? o.default;
  return out;
}

/** Whether these toggles turn off one of the agent's guardrails. */
export function anyDanger(
  options: AgentOption[] | undefined,
  values: Record<string, boolean>,
): boolean {
  return (options ?? []).some((o) => o.danger && (values[o.key] ?? o.default));
}

/**
 * A copilot's toggles, under the copilot picker. With one that turns a
 * guardrail off, it says what that leaves of the copilot's no-editing
 * restriction (`crate::copilot::restriction_args`).
 */
export function CopilotOptionToggles({
  plugin,
  values,
  onChange,
}: {
  plugin: PluginInfo | undefined;
  values: Record<string, boolean>;
  onChange: (values: Record<string, boolean>) => void;
}) {
  const { t } = useTranslation();
  if (!plugin?.options?.length) return null;
  const restriction =
    plugin.id === "claude"
      ? t("copilot.unguardedClaude")
      : plugin.id === "codex"
        ? t("copilot.unguardedCodex")
        : "";
  return (
    <div className="copilot-options">
      <AgentOptionToggles options={plugin.options} values={values} onChange={onChange} />
      {anyDanger(plugin.options, values) && (
        <div className="small copilot-unguarded">
          {t("copilot.unguarded")}
          {restriction && ` ${restriction}`}
        </div>
      )}
    </div>
  );
}

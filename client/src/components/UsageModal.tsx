import { useQuery } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { api, SessionUsage } from "../api";
import { Target } from "../connectionStore";
import { fmtReset } from "../i18n/time";

interface Props {
  target: Target;
  sessionId: string;
  agent: string;
  onClose: () => void;
}

/**
 * Per-session usage popup — token/context and rate-limit info read from the
 * agent's own on-disk transcript (the same data behind `/status` / `/usage`).
 * Best-effort: the daemon matches the newest agent transcript for the session.
 */
export function UsageModal({ target, sessionId, agent, onClose }: Props) {
  const { t } = useTranslation();
  const { data, error, isLoading } = useQuery({
    queryKey: ["usage", target.baseUrl, sessionId],
    queryFn: () => api.sessionUsage(target, sessionId),
    retry: false,
    refetchInterval: 5000,
  });

  return (
    <div className="modal-backdrop" onClick={onClose}>
      <div className="modal usage-modal" onClick={(e) => e.stopPropagation()}>
        <div className="modal-title">
          <span>
            {t("usage.title")} <span className="dim">· {agent}</span>
          </span>
          <button className="btn tiny" onClick={onClose}>
            {t("common.close")}
          </button>
        </div>

        <div className="usage-view">
          {isLoading && <div className="dim">{t("usage.reading")}</div>}
          {error && <div className="error">{String(error)}</div>}
          {data && !data.available && (
            <div className="dim">{data.note ?? t("usage.noData")}</div>
          )}
          {data && data.available && <UsageBody u={data} agent={agent} />}
        </div>
      </div>
    </div>
  );
}

function UsageBody({ u, agent }: { u: SessionUsage; agent: string }) {
  const { t } = useTranslation();
  const balances = u.balances ?? [];
  const ctxPct =
    u.context_tokens != null && u.context_window
      ? Math.min(100, (u.context_tokens / u.context_window) * 100)
      : null;

  return (
    <>
      {u.model && (
        <div className="usage-model mono">{u.model}</div>
      )}

      {u.context_tokens != null && (
        <div className="usage-block">
          <div className="usage-block-head">
            <span>{t(agent === "codex" ? "usage.sessionContextBudget" : "usage.contextWindow")}</span>
            <span className="mono">
              {fmt(u.context_tokens)}
              {u.context_window ? ` / ${fmt(u.context_window)}` : ""}
              {ctxPct != null ? ` · ${ctxPct.toFixed(0)}%` : ""}
            </span>
          </div>
          {ctxPct != null && (
            <div className="usage-bar">
              <div className={"usage-bar-fill " + heat(ctxPct)} style={{ width: `${ctxPct}%` }} />
            </div>
          )}
        </div>
      )}

      {u.model_max_context_window != null && (
        <Stat label={t("usage.modelMaxContext")} value={u.model_max_context_window} />
      )}

      <div className="usage-grid">
        <Stat label={t("usage.input")} value={u.input_tokens} />
        <Stat label={t("usage.cachedInput")} value={u.cached_input_tokens} />
        <Stat label={t("usage.output")} value={u.output_tokens} />
        {u.reasoning_tokens != null && (
          <Stat label={t("usage.reasoning")} value={u.reasoning_tokens} />
        )}
        {u.total_tokens != null && <Stat label={t("usage.total")} value={u.total_tokens} strong />}
      </div>

      {(u.rate_limits.length > 0 || balances.length > 0) && (
        <div className="usage-block">
          <div className="usage-block-head">
            <span>
              {u.provider
                ? t("usage.rateLimitsOf", { provider: u.provider })
                : t("usage.rateLimits")}
            </span>
          </div>
          {u.rate_limits.map((r, i) => (
            <div className="usage-rl" key={i}>
              <div className="usage-block-head sub">
                <span>{r.label}</span>
                <span className="mono">
                  {t("usage.usedAndLeft", {
                    used: r.used_percent.toFixed(1),
                    left: Math.max(0, 100 - r.used_percent).toFixed(1),
                  })}
                  {r.resets_at ? ` · ${t("usage.resets", { when: fmtReset(r.resets_at) })}` : ""}
                </span>
              </div>
              <div className="usage-bar">
                <div
                  className={"usage-bar-fill " + heat(r.used_percent)}
                  style={{ width: `${Math.min(100, r.used_percent)}%` }}
                />
              </div>
            </div>
          ))}
          {balances.map((b, i) => (
            <div className="usage-block-head sub" key={i}>
              <span>{b.label}</span>
              <span className="mono">
                {b.limit != null
                  ? t("usage.balanceOf", {
                      amount: money(b.remaining, b.currency),
                      limit: money(b.limit, b.currency),
                    })
                  : t("usage.balance", { amount: money(b.remaining, b.currency) })}
              </span>
            </div>
          ))}
        </div>
      )}

      <div className="usage-foot dim">
        {u.updated_at && <div>{t("usage.readingLine", { when: u.updated_at })}</div>}
        {u.source && <div className="mono usage-src">{u.source}</div>}
        {u.note && <div>{u.note}</div>}
      </div>
    </>
  );
}

function Stat({ label, value, strong }: { label: string; value: number | null; strong?: boolean }) {
  return (
    <div className={"usage-stat" + (strong ? " strong" : "")}>
      <div className="usage-stat-label">{label}</div>
      <div className="usage-stat-value mono">{value != null ? fmt(value) : "—"}</div>
    </div>
  );
}

function fmt(n: number): string {
  return n.toLocaleString();
}

function money(amount: number, currency: string): string {
  return amount.toLocaleString(undefined, { style: "currency", currency });
}

function heat(pct: number): string {
  if (pct >= 90) return "hot";
  if (pct >= 70) return "warm";
  return "cool";
}

import { useState, type FormEvent } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { enrollDevice } from "../api";
import { useConnStore, type DaemonConn } from "../connectionStore";

/**
 * Asks for the enrollment token right under a host that refused this device:
 * a page opened from another machine, or one whose device token was revoked.
 * Without it the only way in is Manage → Add, for the very daemon that is
 * serving the page.
 */
export function HostSignIn({ daemon }: { daemon: DaemonConn }) {
  const { t } = useTranslation();
  const qc = useQueryClient();
  const updateDaemon = useConnStore((s) => s.updateDaemon);
  const [token, setToken] = useState("");
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);

  const submit = async (e: FormEvent) => {
    e.preventDefault();
    if (!token.trim() || busy) return;
    setBusy(true);
    setErr(null);
    try {
      const res = await enrollDevice(daemon.baseUrl, token.trim(), "desktop", daemon.relayKey);
      updateDaemon(daemon.id, { token: res.device_token });
      qc.invalidateQueries({ queryKey: ["daemon"] });
    } catch (e) {
      setErr(e instanceof Error ? e.message : String(e));
      setBusy(false);
    }
  };

  return (
    <form className="tree-empty host-sign-in" onSubmit={submit}>
      <label htmlFor={`sign-in-${daemon.id}`}>{t("signIn.hint")}</label>
      <div className="host-sign-in-row">
        <input
          id={`sign-in-${daemon.id}`}
          className="input mono"
          placeholder={t("connection.tokenLabel")}
          value={token}
          autoComplete="off"
          autoCapitalize="none"
          spellCheck={false}
          onChange={(e) => setToken(e.target.value)}
        />
        <button className="btn primary" type="submit" disabled={busy || !token.trim()}>
          {busy ? t("signIn.connecting") : t("signIn.connect")}
        </button>
      </div>
      {err && <div className="error-line">{err}</div>}
    </form>
  );
}

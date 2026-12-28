import { useQuery } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { api } from "../api";
import type { Target } from "../connectionStore";
import { baseName } from "../paths";
import { MediaPlayer, type MediaKind } from "./MediaPlayer";
import { PageFrame } from "./PageFrame";

/** A changed file, as the diff viewer has it. */
interface Change {
  target: Target;
  sessionId: string;
  path: string;
  untracked: boolean;
  commit?: string;
}

/** The address of one side of a change; none (a 404) if the file isn't there. */
function useSideUrl(c: Change, side: "before" | "after", enabled = true) {
  const query = useQuery({
    queryKey: ["scmPage", c.target.baseUrl, c.sessionId, c.path, c.commit ?? null, side],
    queryFn: () => api.scmPreviewUrl(c.target, c.sessionId, c.path, side, c.commit),
    enabled,
    retry: false,
    // One address per opening: a new one would load the file again.
    staleTime: Infinity,
    gcTime: 0,
  });
  const absent = (query.error as { status?: number } | null)?.status === 404;
  return { ...query, absent };
}

/** A changed video or sound: the version before next to the one after. */
export function MediaChange({ kind, ...change }: Change & { kind: MediaKind }) {
  const { t } = useTranslation();
  const before = useSideUrl(change, "before", !change.untracked);
  const after = useSideUrl(change, "after");
  if (before.isLoading || after.isLoading) {
    return <div className="dim">{t("diffModal.loadingFile")}</div>;
  }
  if (after.absent && (change.untracked || before.absent)) {
    return <div className="error">{String(after.error)}</div>;
  }
  const sides = [
    { name: "before" as const, ...before },
    { name: "after" as const, ...after },
  ].filter((s) => s.data || (s.error && !s.absent));
  return (
    <div className={`image-diff ${kind}-diff`}>
      {sides.map((s) => (
        <figure key={s.name} className="image-side">
          {sides.length > 1 && <figcaption className="dim">{t(`diffModal.${s.name}`)}</figcaption>}
          {s.data ? (
            <MediaPlayer kind={kind} url={s.data} />
          ) : (
            <div className="error">{String(s.error)}</div>
          )}
        </figure>
      ))}
    </div>
  );
}

/** A changed HTML page as it now renders, or as it did before it was deleted. */
export function PageChange(change: Change) {
  const { t } = useTranslation();
  const after = useSideUrl(change, "after");
  const before = useSideUrl(change, "before", after.absent && !change.untracked);
  const url = after.data ?? before.data;
  if (url) {
    return (
      <>
        {before.data && (
          <div className="dim file-note">{t("diffModal.showingBeforeDeletion")}</div>
        )}
        <PageFrame url={url} title={baseName(change.path)} />
      </>
    );
  }
  if (after.isLoading || before.isLoading) {
    return <div className="dim file-note">{t("diffModal.loadingFile")}</div>;
  }
  return <div className="error file-note">{String(before.error ?? after.error)}</div>;
}

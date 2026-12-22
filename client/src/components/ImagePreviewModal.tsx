import { useEffect, useMemo, useRef, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { api, type HostFile } from "../api";
import { Target } from "../connectionStore";
import { triggerDownload } from "../download";
import { formatFileSize } from "../format";
import { baseName, imageType } from "../paths";
import { useObjectUrl } from "../useObjectUrl";

interface Props {
  target: Target;
  sessionId: string;
  file: HostFile;
  onClose: () => void;
}

/**
 * An image the terminal printed the path of, shown at a size that fits the
 * window, with a button to save it. Download saves the bytes on show, even if
 * the agent has written the file again since.
 *
 * The dialog takes the keyboard from the terminal while it is open: the click
 * that opened it left the focus there, so Escape would otherwise reach the
 * agent and interrupt it.
 */
export function ImagePreviewModal({ target, sessionId, file, onClose }: Props) {
  const { t } = useTranslation();
  const name = baseName(file.resolved);
  const dialogRef = useRef<HTMLDivElement>(null);
  const [broken, setBroken] = useState(false);

  useEffect(() => {
    const before = document.activeElement;
    dialogRef.current?.focus();
    return () => {
      if (before instanceof HTMLElement) before.focus({ preventScroll: true });
    };
  }, []);

  const { data, error, isLoading } = useQuery({
    queryKey: ["hostImage", target.baseUrl, sessionId, file.resolved],
    queryFn: () => api.downloadHostFile(target, sessionId, file.resolved),
    retry: false,
    // One fetch per opening: not again while it's open, and never an earlier
    // opening's bytes, since agents rewrite the same screenshot path.
    staleTime: Infinity,
    gcTime: 0,
  });
  // The daemon sends every download as octet-stream; `<img>` wants the type.
  const image = useMemo(
    () => data?.blob.slice(0, data.blob.size, imageType(name) ?? ""),
    [data, name],
  );
  const url = useObjectUrl(image);

  return (
    <div
      className="modal-backdrop"
      onMouseDown={(e) => {
        // Only a press that starts on the backdrop, so that dragging the
        // dialog's resize grip out over it doesn't close it (see DiffModal).
        if (e.target === e.currentTarget) onClose();
      }}
      onKeyDown={(e) => {
        if (e.key !== "Escape") return;
        e.stopPropagation();
        onClose();
      }}
    >
      <div
        ref={dialogRef}
        className="modal diff-modal image-modal"
        role="dialog"
        aria-modal="true"
        aria-label={name}
        tabIndex={-1}
      >
        <div className="modal-title">
          <span className="mono" title={file.resolved}>
            {name}
          </span>
          <span className="diff-modal-actions">
            <span className="dim small">{formatFileSize(file.size)}</span>
            <button
              className="btn tiny primary"
              disabled={!data}
              onClick={() => data && triggerDownload(data.blob, data.filename ?? name)}
            >
              {t("imagePreview.download")}
            </button>
            <button className="btn tiny" onClick={onClose}>
              {t("common.close")}
            </button>
          </span>
        </div>
        <div className="diff-view diff-image-view">
          {isLoading && <div className="dim">{t("imagePreview.loading")}</div>}
          {error && <div className="error">{String(error)}</div>}
          {broken && <div className="dim">{t("imagePreview.notAnImage")}</div>}
          {url && !broken && (
            <img className="diff-image" src={url} alt={name} onError={() => setBroken(true)} />
          )}
        </div>
      </div>
    </div>
  );
}

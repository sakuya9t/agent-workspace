import { useEffect, useRef, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import type { HostFile } from "../api";
import { formatFileSize } from "../format";
import { baseName } from "../paths";

interface Props {
  file: HostFile;
  /** Names the kind of preview, for its size: `image-modal`, `page-modal`. */
  className: string;
  /** Buttons before Close. */
  actions: ReactNode;
  onClose: () => void;
  children: ReactNode;
}

/**
 * The frame around a file the terminal printed the path of: its name, its size
 * and the buttons, over whatever shows the file.
 *
 * The dialog takes the keyboard from the terminal while it is open: the click
 * that opened it left the focus there, so Escape would otherwise reach the
 * agent and interrupt it.
 */
export function PreviewDialog({ file, className, actions, onClose, children }: Props) {
  const { t } = useTranslation();
  const name = baseName(file.resolved);
  const dialogRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    const before = document.activeElement;
    dialogRef.current?.focus();
    return () => {
      if (before instanceof HTMLElement) before.focus({ preventScroll: true });
    };
  }, []);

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
        className={`modal diff-modal preview-modal ${className}`}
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
            {actions}
            <button className="btn tiny" onClick={onClose}>
              {t("common.close")}
            </button>
          </span>
        </div>
        {children}
      </div>
    </div>
  );
}

import type { ReactNode } from "react";
import { useMutation, useQuery } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { api, type HostFile } from "../api";
import { Target } from "../connectionStore";
import { triggerDownload } from "../download";
import { baseName } from "../paths";
import { PreviewDialog } from "./PreviewDialog";

export interface HostPreviewProps {
  target: Target;
  sessionId: string;
  file: HostFile;
  onClose: () => void;
}

/**
 * The dialog for a file the browser loads from the daemon itself, by an address
 * (`api.hostPreviewUrl`), rather than from bytes this client fetched: an HTML
 * page, with the files around it, or a video or sound, a part at a time.
 * `children` shows what is at the address.
 */
export function HostPreview({
  target,
  sessionId,
  file,
  onClose,
  className,
  children,
}: HostPreviewProps & { className: string; children: (url: string) => ReactNode }) {
  const { t } = useTranslation();

  const url = useQuery({
    queryKey: ["hostPreview", target.baseUrl, sessionId, file.resolved],
    queryFn: () => api.hostPreviewUrl(target, sessionId, file.resolved),
    retry: false,
    // One address per opening: a new one would load the file again.
    staleTime: Infinity,
    gcTime: 0,
  });
  const download = useMutation({
    mutationFn: () => api.downloadHostFile(target, sessionId, file.resolved),
    onSuccess: ({ blob, filename }) => triggerDownload(blob, filename ?? baseName(file.resolved)),
  });
  const error = url.error ?? download.error;

  return (
    <PreviewDialog
      file={file}
      className={className}
      onClose={onClose}
      actions={
        <>
          {url.data && (
            <a className="btn tiny" href={url.data} target="_blank" rel="noopener noreferrer">
              {t("preview.newTab")}
            </a>
          )}
          <button
            className="btn tiny primary"
            disabled={download.isPending}
            onClick={() => download.mutate()}
          >
            {t(download.isPending ? "preview.downloading" : "preview.download")}
          </button>
        </>
      }
    >
      {error && <div className="error preview-error">{String(error)}</div>}
      {url.data && children(url.data)}
    </PreviewDialog>
  );
}

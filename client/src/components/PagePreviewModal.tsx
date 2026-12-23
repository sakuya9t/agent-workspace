import { useMutation, useQuery } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { api, type HostFile } from "../api";
import { Target } from "../connectionStore";
import { triggerDownload } from "../download";
import { baseName } from "../paths";
import { PreviewDialog } from "./PreviewDialog";

interface Props {
  target: Target;
  sessionId: string;
  file: HostFile;
  onClose: () => void;
}

/**
 * What the page may do. The daemon sends the same flags with the page (`POLICY`
 * in page_preview.rs), which is what holds in a separate tab. Never
 * `allow-same-origin`: the page would get this client's storage and tokens.
 */
const SANDBOX =
  "allow-scripts allow-forms allow-modals allow-popups allow-popups-to-escape-sandbox allow-downloads allow-pointer-lock";

/**
 * An HTML page the terminal printed the path of. The browser loads it from the
 * daemon, along with the images, scripts and videos it finds next to it there.
 * Download saves the page alone.
 */
export function PagePreviewModal({ target, sessionId, file, onClose }: Props) {
  const { t } = useTranslation();
  const name = baseName(file.resolved);

  const page = useQuery({
    queryKey: ["hostPage", target.baseUrl, sessionId, file.resolved],
    queryFn: () => api.openHostPage(target, sessionId, file.resolved),
    retry: false,
    // One address per opening: a new one would reload the page.
    staleTime: Infinity,
    gcTime: 0,
  });
  const download = useMutation({
    mutationFn: () => api.downloadHostFile(target, sessionId, file.resolved),
    onSuccess: ({ blob, filename }) => triggerDownload(blob, filename ?? name),
  });
  const error = page.error ?? download.error;

  return (
    <PreviewDialog
      file={file}
      className="page-modal"
      onClose={onClose}
      actions={
        <>
          {page.data && (
            <a className="btn tiny" href={page.data} target="_blank" rel="noopener noreferrer">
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
      {error && <div className="error page-modal-error">{String(error)}</div>}
      {page.data && (
        <iframe
          className="page-frame"
          src={page.data}
          title={name}
          sandbox={SANDBOX}
          allow="fullscreen"
          referrerPolicy="no-referrer"
        />
      )}
    </PreviewDialog>
  );
}

import { useMemo, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { api, type HostFile } from "../api";
import { Target } from "../connectionStore";
import { triggerDownload } from "../download";
import { baseName, imageType } from "../paths";
import { useObjectUrl } from "../useObjectUrl";
import { PreviewDialog } from "./PreviewDialog";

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
 */
export function ImagePreviewModal({ target, sessionId, file, onClose }: Props) {
  const { t } = useTranslation();
  const name = baseName(file.resolved);
  const [broken, setBroken] = useState(false);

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
    <PreviewDialog
      file={file}
      className="image-modal"
      onClose={onClose}
      actions={
        <button
          className="btn tiny primary"
          disabled={!data}
          onClick={() => data && triggerDownload(data.blob, data.filename ?? name)}
        >
          {t("preview.download")}
        </button>
      }
    >
      <div className="diff-view diff-image-view">
        {isLoading && <div className="dim">{t("preview.loadingImage")}</div>}
        {error && <div className="error">{String(error)}</div>}
        {broken && <div className="dim">{t("preview.notAnImage")}</div>}
        {url && !broken && (
          <img className="diff-image" src={url} alt={name} onError={() => setBroken(true)} />
        )}
      </div>
    </PreviewDialog>
  );
}

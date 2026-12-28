import { useState } from "react";
import { useTranslation } from "react-i18next";
import { HostPreview, type HostPreviewProps } from "./HostPreview";

/**
 * A sound file the terminal printed the path of, streamed from the daemon like a
 * video (`VideoPreviewModal`). Which formats play is up to the browser; Download
 * works for any.
 */
export function AudioPreviewModal(props: HostPreviewProps) {
  const { t } = useTranslation();
  const [broken, setBroken] = useState(false);

  return (
    <HostPreview {...props} className="audio-modal">
      {(url) => (
        <div className="diff-view diff-image-view">
          {broken ? (
            <div className="dim">{t("preview.notPlayable")}</div>
          ) : (
            <audio className="preview-audio" src={url} controls onError={() => setBroken(true)} />
          )}
        </div>
      )}
    </HostPreview>
  );
}

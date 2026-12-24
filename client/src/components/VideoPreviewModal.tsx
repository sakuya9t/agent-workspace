import { useState } from "react";
import { useTranslation } from "react-i18next";
import { HostPreview, type HostPreviewProps } from "./HostPreview";

/**
 * A video the terminal printed the path of. The browser streams it from the
 * daemon, so a long one starts at once and can be skipped through. Which
 * formats play is up to the browser; Download works for any.
 */
export function VideoPreviewModal(props: HostPreviewProps) {
  const { t } = useTranslation();
  const [broken, setBroken] = useState(false);
  // A codec the browser lacks (ProRes in a .mov) is no error to it as long as it
  // can play the sound.
  const [soundOnly, setSoundOnly] = useState(false);

  return (
    <HostPreview {...props} className="video-modal">
      {(url) => (
        <div className="diff-view diff-image-view preview-video-view">
          {soundOnly && !broken && <div className="dim">{t("preview.soundOnly")}</div>}
          {broken ? (
            <div className="dim">{t("preview.notPlayable")}</div>
          ) : (
            // playsInline: an iPhone would leave the dialog for its own player.
            <video
              className="preview-video"
              src={url}
              controls
              playsInline
              onLoadedMetadata={(e) => setSoundOnly(e.currentTarget.videoWidth === 0)}
              onError={() => setBroken(true)}
            />
          )}
        </div>
      )}
    </HostPreview>
  );
}

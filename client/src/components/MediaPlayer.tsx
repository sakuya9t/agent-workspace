import { useState } from "react";
import { useTranslation } from "react-i18next";

export type MediaKind = "video" | "audio";

interface Props {
  kind: MediaKind;
  url: string;
  /** Whether the dialog around it has a Download button to point to. */
  downloadable?: boolean;
}

/**
 * A video or sound the browser streams from the daemon, so a long one starts at
 * once and can be skipped through. Which formats play is up to the browser.
 */
export function MediaPlayer({ kind, url, downloadable = false }: Props) {
  const { t } = useTranslation();
  const [broken, setBroken] = useState(false);
  // A codec the browser lacks (ProRes in a .mov) is no error to it as long as it
  // can play the sound.
  const [soundOnly, setSoundOnly] = useState(false);
  const texts = downloadable ? "preview" : "diffModal";

  if (broken) return <div className="dim">{t(`${texts}.notPlayable`)}</div>;
  if (kind === "audio") {
    return <audio className="preview-audio" src={url} controls onError={() => setBroken(true)} />;
  }
  return (
    <>
      {soundOnly && <div className="dim">{t(`${texts}.soundOnly`)}</div>}
      {/* playsInline: an iPhone would leave the dialog for its own player. */}
      <video
        className="preview-video"
        src={url}
        controls
        playsInline
        onLoadedMetadata={(e) => setSoundOnly(e.currentTarget.videoWidth === 0)}
        onError={() => setBroken(true)}
      />
    </>
  );
}

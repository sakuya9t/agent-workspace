import { HostPreview, type HostPreviewProps } from "./HostPreview";
import { MediaPlayer } from "./MediaPlayer";

/** A sound file the terminal printed the path of. Download works for any format. */
export function AudioPreviewModal(props: HostPreviewProps) {
  return (
    <HostPreview {...props} className="audio-modal">
      {(url) => (
        <div className="diff-view diff-image-view">
          <MediaPlayer kind="audio" url={url} downloadable />
        </div>
      )}
    </HostPreview>
  );
}

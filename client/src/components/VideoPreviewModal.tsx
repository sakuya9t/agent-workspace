import { HostPreview, type HostPreviewProps } from "./HostPreview";
import { MediaPlayer } from "./MediaPlayer";

/** A video the terminal printed the path of. Download works for any format. */
export function VideoPreviewModal(props: HostPreviewProps) {
  return (
    <HostPreview {...props} className="video-modal">
      {(url) => (
        <div className="diff-view diff-image-view preview-video-view">
          <MediaPlayer kind="video" url={url} downloadable />
        </div>
      )}
    </HostPreview>
  );
}

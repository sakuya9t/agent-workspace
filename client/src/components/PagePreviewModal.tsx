import { baseName } from "../paths";
import { HostPreview, type HostPreviewProps } from "./HostPreview";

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
export function PagePreviewModal(props: HostPreviewProps) {
  return (
    <HostPreview {...props} className="page-modal">
      {(url) => (
        <iframe
          className="page-frame"
          src={url}
          title={baseName(props.file.resolved)}
          sandbox={SANDBOX}
          allow="fullscreen"
          referrerPolicy="no-referrer"
        />
      )}
    </HostPreview>
  );
}

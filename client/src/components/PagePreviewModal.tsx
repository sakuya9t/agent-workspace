import { baseName } from "../paths";
import { HostPreview, type HostPreviewProps } from "./HostPreview";
import { PageFrame } from "./PageFrame";

/** An HTML page the terminal printed the path of. Download saves the page alone. */
export function PagePreviewModal(props: HostPreviewProps) {
  return (
    <HostPreview {...props} className="page-modal">
      {(url) => <PageFrame url={url} title={baseName(props.file.resolved)} />}
    </HostPreview>
  );
}

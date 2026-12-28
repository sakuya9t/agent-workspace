/**
 * What the page may do. The daemon sends the same flags with the page (`POLICY`
 * in page_preview.rs), which is what holds in a separate tab. Never
 * `allow-same-origin`: the page would get this client's storage and tokens.
 */
const SANDBOX =
  "allow-scripts allow-forms allow-modals allow-popups allow-popups-to-escape-sandbox allow-downloads allow-pointer-lock";

/**
 * An HTML page from the daemon host, at an address the daemon issued for it. The
 * browser loads it from there, along with the images, scripts and videos it
 * finds next to it.
 */
export function PageFrame({ url, title }: { url: string; title: string }) {
  return (
    <iframe
      className="page-frame"
      src={url}
      title={title}
      sandbox={SANDBOX}
      allow="fullscreen"
      referrerPolicy="no-referrer"
    />
  );
}

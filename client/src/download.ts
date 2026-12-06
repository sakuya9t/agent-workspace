/**
 * Save a Blob to the user's machine via a synthetic download link. Shared by
 * "Save conversation" and the terminal's host-file links: both fetch with the
 * daemon's auth headers (which a plain `<a href>` can't carry) and hand the
 * bytes to the browser this way.
 */
export function triggerDownload(blob: Blob, filename: string): void {
  const url = URL.createObjectURL(blob);
  const a = document.createElement("a");
  a.href = url;
  a.download = filename;
  document.body.appendChild(a);
  a.click();
  a.remove();
  // Revoke on the next tick — some browsers abort the download if the object
  // URL is released synchronously during the click.
  setTimeout(() => URL.revokeObjectURL(url), 0);
}

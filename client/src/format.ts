// Small display formatters shared across components.

/**
 * Human-readable file size. Used wherever we report a size limit to the user, so
 * the terminal's attach path and the Details panel's upload path phrase the same
 * 100 MiB cap the same way.
 */
export const formatBytes = (n: number) => `${(n / (1024 * 1024)).toFixed(1)} MB`;

/**
 * A file's size at the scale it has — `512 B`, `48.2 KB`, `3.1 MB` — for
 * naming one particular file, where `formatBytes`' fixed MB would print most
 * screenshots as `0.0 MB`.
 */
export function formatFileSize(n: number): string {
  if (n < 1024) return `${n} B`;
  const units = ["KB", "MB", "GB", "TB"];
  let v = n / 1024;
  let i = 0;
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i++;
  }
  return `${v.toFixed(1)} ${units[i]}`;
}

/** `13 GB`, `4.4 GB`: memory, as the job queue writes it. */
export const formatSize = (n: number) => formatFileSize(n).replace(".0 ", " ");

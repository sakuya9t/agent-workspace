/**
 * Shorten a long absolute path to a ".../parent/leaf" display form, keeping
 * the separator the path uses (a Windows host reports `C:\Users\…`).
 */
export function shortPath(p: string): string {
  const sep = !p.includes("/") && p.includes("\\") ? "\\" : "/";
  const parts = p.split(sep);
  if (parts.length <= 3) return p;
  return `...${sep}` + parts.slice(-2).join(sep);
}

/** The last component of a host path, under either separator (a Windows host
 *  reports `C:\Users\…`). */
export function baseName(p: string): string {
  return p.split(/[\\/]/).pop() || p;
}

const IMAGE_TYPES: Record<string, string> = {
  png: "image/png",
  jpg: "image/jpeg",
  jpeg: "image/jpeg",
  gif: "image/gif",
  webp: "image/webp",
};

/** The MIME type of an image the client shows inline, by the file's extension;
 *  null for any other file. Not SVG: it is a document that can hold scripts. */
export function imageType(path: string): string | null {
  const ext = path.match(/\.([A-Za-z]+)$/)?.[1].toLowerCase();
  return (ext && IMAGE_TYPES[ext]) || null;
}

/** Is this an HTML page, by the file's extension? */
export function isHtmlPage(path: string): boolean {
  return /\.html?$/i.test(path);
}

/** Is this a video browsers can usually play, by the file's extension? */
export function isVideo(path: string): boolean {
  return /\.(mp4|m4v|mov|webm|mkv)$/i.test(path);
}

/** Is this a sound file browsers can usually play, by the file's extension? */
export function isAudio(path: string): boolean {
  return /\.(mp3|wav|ogg|oga|opus|m4a|aac|flac|weba)$/i.test(path);
}

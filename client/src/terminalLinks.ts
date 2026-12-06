import type { IBufferCell, IBufferRange, IDisposable, Terminal } from "@xterm/xterm";
import { MAX_STAT_PATHS, type HostFile } from "./api";
import { findPathCandidates, pickLinks, type RowCells } from "./terminalPaths";

/**
 * Host-file links: a path the session printed (a screenshot, a report, a build
 * artifact on the daemon host) is underlined on hover and downloads on click.
 *
 * Finding the paths is `terminalPaths.ts`. This is the xterm half: read the
 * rows around the hovered line, ask the daemon which candidates are real files,
 * and own the click.
 *
 * The click is handled here rather than through xterm's `ILink.activate`, for
 * two reasons. xterm activates only when the *same link object* is current at
 * mousedown and at mouseup, but a TUI that repaints the rows under the pointer
 * (Claude Code does, while it works) makes xterm drop the link and ask for it
 * again, so the click is lost. And the press would also be reported to a TUI
 * that holds mouse reporting, which acts on it. So a press on a link is caught
 * in the capture phase and kept from xterm entirely; the release activates if
 * the pointer is still on a link to the same path.
 */

export interface HostFileLinkOptions {
  /** `api.statHostFiles`, bound to the session. */
  stat: (paths: string[]) => Promise<(HostFile | null)[]>;
  /** The user clicked the link to `file`. */
  open: (file: HostFile) => void;
  /** Tooltip shown while hovering the link to `file`. */
  title: (file: HostFile) => string;
}

/** Rows read above and below the hovered one: how far a wrapped path may reach. */
const WINDOW_ROWS = 8;
/** How long the daemon's answer about one path is trusted. A miss expires
 *  quickly: the agent may be about to write the file it just named. */
const HIT_TTL_MS = 30_000;
const MISS_TTL_MS = 4_000;

export function attachHostFileLinks(
  term: Terminal,
  container: HTMLElement,
  opts: HostFileLinkOptions,
): IDisposable {
  const known = new Map<string, { file: HostFile | null; at: number }>();
  const inFlight = new Map<string, Promise<void>>();

  /** The daemon's answer for `path`: a file, null for none, undefined if we
   *  haven't asked (or the answer has gone stale). */
  const lookup = (path: string): HostFile | null | undefined => {
    const k = known.get(path);
    if (!k) return undefined;
    if (Date.now() - k.at > (k.file ? HIT_TTL_MS : MISS_TTL_MS)) return undefined;
    return k.file;
  };

  const ask = (paths: string[]): Promise<void> => {
    const waits: Promise<void>[] = [];
    const fresh: string[] = [];
    for (const p of paths) {
      const pending = inFlight.get(p);
      if (pending) waits.push(pending);
      else if (lookup(p) === undefined) fresh.push(p);
    }
    if (fresh.length) {
      const req = opts.stat(fresh).then(
        (files) => {
          const at = Date.now();
          fresh.forEach((p, i) => known.set(p, { file: files[i] ?? null, at }));
        },
        () => {
          // Unreachable daemon, old daemon without the route: no links, and
          // don't hammer it while the pointer sits on this line.
          const at = Date.now();
          for (const p of fresh) known.set(p, { file: null, at });
        },
      );
      const done = req.finally(() => {
        for (const p of fresh) inFlight.delete(p);
      });
      for (const p of fresh) inFlight.set(p, done);
      waits.push(done);
    }
    return Promise.all(waits).then(() => undefined);
  };

  /** The link the pointer is on, as xterm last reported it. */
  let hovered: { file: HostFile; range: IBufferRange } | null = null;
  /** The path whose link a press landed on, until the release. */
  let pressed: string | null = null;

  const setTitle = (text: string | null) => {
    const el = term.element;
    if (!el) return;
    if (text) el.title = text;
    else el.removeAttribute("title");
  };

  const reusable: { cell?: IBufferCell } = {};
  const rowCells = (y: number): RowCells | null => {
    const line = term.buffer.active.getLine(y);
    if (!line) return null;
    const out: RowCells = [];
    for (let x = 0; x < term.cols; x++) {
      const cell = line.getCell(x, reusable.cell);
      if (!cell) {
        out.push(" ");
        continue;
      }
      reusable.cell = cell;
      out.push(cell.getWidth() === 0 ? "" : cell.getChars() || " ");
    }
    return out;
  };

  const provider = term.registerLinkProvider({
    provideLinks(bufferLineNumber, callback) {
      const buf = term.buffer.active;
      const cols = term.cols;
      const y = bufferLineNumber - 1; // 0-based buffer row
      const top = Math.max(0, y - WINDOW_ROWS);
      const bottom = Math.min(buf.length - 1, y + WINDOW_ROWS);
      const rows: RowCells[] = [];
      const wrapped: boolean[] = [];
      for (let r = top; r <= bottom; r++) {
        const cells = rowCells(r);
        if (!cells) break;
        rows.push(cells);
        // The window's first row starts a line even if it continues one above.
        wrapped.push(r > top && !!buf.getLine(r)?.isWrapped);
      }
      const here = y - top;
      const candidates = findPathCandidates(rows, wrapped, cols).filter(
        (c) => c.start.row <= here && here <= c.end.row,
      );
      if (candidates.length === 0) {
        callback(undefined);
        return;
      }
      const paths = [...new Set(candidates.flatMap((c) => c.paths))].slice(0, MAX_STAT_PATHS);

      const answer = () => {
        const hits = pickLinks(candidates, cols, (p) => lookup(p) ?? null);
        if (hits.length === 0) {
          callback(undefined);
          return;
        }
        callback(
          hits.map(({ candidate: c, file }) => {
            const range: IBufferRange = {
              start: { x: c.start.x + 1, y: top + c.start.row + 1 },
              end: { x: c.end.x + 1, y: top + c.end.row + 1 },
            };
            return {
              range,
              text: file.path,
              decorations: { pointerCursor: true, underline: true },
              // The click is ours (see the module comment); xterm's own
              // activation would fire a second download, or none at all.
              activate: () => {},
              hover: () => {
                hovered = { file, range };
                setTitle(opts.title(file));
              },
              leave: () => {
                if (hovered?.range === range) {
                  hovered = null;
                  setTitle(null);
                }
              },
            };
          }),
        );
      };
      if (paths.every((p) => lookup(p) !== undefined)) answer();
      else void ask(paths).then(answer);
    },
  });

  /** Is the pointer of `e` on a cell inside `range`? */
  const inside = (e: MouseEvent, range: IBufferRange): boolean => {
    const screen = term.element?.querySelector(".xterm-screen");
    const r = screen?.getBoundingClientRect();
    if (!r || r.width <= 0 || r.height <= 0) return false;
    const col = Math.floor(((e.clientX - r.left) / r.width) * term.cols) + 1;
    const row = Math.floor(((e.clientY - r.top) / r.height) * term.rows);
    if (col < 1 || col > term.cols || row < 0 || row >= term.rows) return false;
    const y = term.buffer.active.viewportY + row + 1;
    const at = y * term.cols + col;
    return (
      range.start.y * term.cols + range.start.x <= at && at <= range.end.y * term.cols + range.end.x
    );
  };

  const onMouseDown = (e: MouseEvent) => {
    // Shift (and Option on a Mac) is the force-selection gesture: a drag that
    // starts on a path must still be able to select it.
    if (e.button !== 0 || e.shiftKey || e.altKey || !hovered || !inside(e, hovered.range)) return;
    pressed = hovered.file.path;
    // Keep the press from the TUI's mouse reporting and from xterm's selection.
    e.preventDefault();
    e.stopPropagation();
    term.focus();
  };
  const onMouseUp = (e: MouseEvent) => {
    if (pressed === null) return;
    const path = pressed;
    pressed = null;
    if (e.button !== 0 || !hovered || hovered.file.path !== path || !inside(e, hovered.range)) return;
    opts.open(hovered.file);
  };

  container.addEventListener("mousedown", onMouseDown, true);
  window.addEventListener("mouseup", onMouseUp, true);
  return {
    dispose() {
      provider.dispose();
      container.removeEventListener("mousedown", onMouseDown, true);
      window.removeEventListener("mouseup", onMouseUp, true);
      setTitle(null);
      hovered = null;
    },
  };
}

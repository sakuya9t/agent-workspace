import type { IBufferCell, IBufferRange, IDisposable, ILink, Terminal } from "@xterm/xterm";
import { MAX_STAT_PATHS, type HostFile } from "./api";
import {
  findFileHyperlinks,
  findPathCandidates,
  findUnderlinedRuns,
  normalizeLabel,
  pickLinks,
  type PathCandidate,
  type RowCells,
} from "./terminalPaths";

/**
 * Terminal links. A path the session printed (a screenshot, a report, a build
 * artifact on the daemon host) is underlined on hover and opens on click: the
 * caller previews an image or HTML page and downloads anything else.
 * A web link the session drew as an OSC 8 hyperlink (Codex draws every
 * Markdown link to a URL that way) opens in a new tab.
 *
 * Finding the paths is `terminalPaths.ts`. This is the xterm half: read the
 * rows around the hovered line, ask the daemon which candidates are real files,
 * and own the click. The web links are xterm's own (its OSC 8 provider); only
 * their click is taken over, through `linkHandler`.
 *
 * A file can be an OSC 8 hyperlink too: agy draws every Markdown link to one as
 * a `file://` hyperlink. xterm's provider only takes http and https, and stays
 * that way (nothing else may become a link unchecked). The target is read from
 * the cells here instead, and is asked about and opened like a printed path.
 *
 * The click is handled here rather than through xterm's `ILink.activate`, for
 * two reasons. xterm activates only when the *same link object* is current at
 * mousedown and at mouseup, but a TUI that repaints the rows under the pointer
 * makes xterm drop the link and ask for it again, so the click is lost. Claude
 * Code repaints them while it works; Codex redraws a link in another colour
 * when the pointer moves onto it, presses it and lets go, which lost nearly
 * every click on one. And the press would also be reported to a TUI that holds
 * mouse reporting, which acts on it. So a press on a link is caught in the
 * capture phase and kept from xterm entirely; the release activates if the
 * pointer is still on a link to the same target.
 *
 * Codex draws a Markdown link to a local file as its underlined label, with no
 * path on screen at all. For those the daemon reads the label → path pairs from
 * the agent's transcript (`files/links`), and underlined text that matches a
 * label is linked to that path like a printed one.
 */

export interface TerminalLinkOptions {
  /** `api.statHostFiles`, bound to the session. */
  stat: (paths: string[]) => Promise<(HostFile | null)[]>;
  /** The user clicked the link to `file`. */
  open: (file: HostFile) => void;
  /** Tooltip shown while hovering the link to `file`. */
  title: (file: HostFile) => string;
  /** `api.hostFileLinks`, bound to the session: the Markdown file links in the
   *  agent's latest replies, for labels drawn without their path. */
  labels: () => Promise<{ label: string; target: string }[]>;
  /** The user clicked a web link to `url` (http or https). */
  openUrl: (url: string) => void;
  /** Tooltip shown while hovering a web link to `url`. */
  urlTitle: (url: string) => string;
}

/** The link the pointer is on, as xterm last reported it. `key` names its
 *  target, so the same link redrawn under the pointer still matches. */
interface HoveredLink {
  key: string;
  range: IBufferRange;
  open: () => void;
}

/** Rows read above and below the hovered one: how far a wrapped path may reach. */
const WINDOW_ROWS = 8;
/** How long the daemon's answer about one path is trusted. A miss expires
 *  quickly: the agent may be about to write the file it just named. */
const HIT_TTL_MS = 30_000;
const MISS_TTL_MS = 4_000;
/** How soon underlined text that matches no known label asks for the labels
 *  again: the agent may have just written the reply that holds it. */
const LABELS_RETRY_MS = 5_000;

export function attachTerminalLinks(
  term: Terminal,
  container: HTMLElement,
  opts: TerminalLinkOptions,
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

  /** Label → target, from the agent's transcript (see `opts.labels`). */
  let labels = new Map<string, string>();
  let labelsAt = 0;
  let labelsInFlight: Promise<void> | null = null;
  /** The labels, fetched again first if `wanted` holds one we don't know and
   *  the last fetch is old enough. */
  const labelsFor = (wanted: string[]): Promise<Map<string, string>> => {
    const stale = Date.now() - labelsAt > LABELS_RETRY_MS;
    if (!stale || wanted.every((w) => labels.has(w))) return Promise.resolve(labels);
    labelsInFlight ??= opts
      .labels()
      .then(
        (list) => {
          labels = new Map(list.map((l) => [normalizeLabel(l.label), l.target]));
        },
        () => {
          // An old daemon without the route, or no transcript: keep what we had.
        },
      )
      .finally(() => {
        labelsAt = Date.now();
        labelsInFlight = null;
      });
    return labelsInFlight.then(() => labels);
  };

  let hovered: HoveredLink | null = null;
  /** The key of the link a press landed on, until the release. */
  let pressed: string | null = null;

  const setTitle = (text: string | null) => {
    const el = term.element;
    if (!el) return;
    if (text) el.title = text;
    else el.removeAttribute("title");
  };

  const reusable: { cell?: IBufferCell } = {};
  /** The target of the OSC 8 hyperlink `cell` is part of. xterm's API has no
   *  way to ask (5.5.0), so this reads what its own provider reads. */
  const hrefOf = (cell: IBufferCell): string | undefined => {
    const c = cell as IBufferCell & {
      hasExtendedAttrs?: () => number;
      extended?: { urlId?: number };
    };
    // Without them `extended` is left over from the cell read before.
    if (!c.hasExtendedAttrs?.() || !c.extended?.urlId) return undefined;
    const links = (
      term as unknown as {
        _core?: { _oscLinkService?: { getLinkData?: (id: number) => { uri: string } | undefined } };
      }
    )._core?._oscLinkService;
    return links?.getLinkData?.(c.extended.urlId)?.uri;
  };

  /** Row `y`'s characters, the hyperlink target of each cell that has one, and
   *  which cells are underlined with none: those may be a link's label. */
  const rowCells = (
    y: number,
  ): { chars: RowCells; hrefs: (string | undefined)[]; under: boolean[] } | null => {
    const line = term.buffer.active.getLine(y);
    if (!line) return null;
    const chars: RowCells = [];
    const hrefs: (string | undefined)[] = [];
    const under: boolean[] = [];
    for (let x = 0; x < term.cols; x++) {
      const cell = line.getCell(x, reusable.cell);
      if (!cell) {
        chars.push(" ");
        hrefs.push(undefined);
        under.push(false);
        continue;
      }
      reusable.cell = cell;
      chars.push(cell.getWidth() === 0 ? "" : cell.getChars() || " ");
      const href = hrefOf(cell);
      hrefs.push(href);
      under.push(cell.isUnderline() !== 0 && !href);
    }
    return { chars, hrefs, under };
  };

  /**
   * WORKAROUND (@xterm/xterm 5.5.0): the linkifier applies a late answer to the
   * cell the pointer was on when it asked, and ignores moves along the row until
   * then. So a pointer that reached a link while the daemon was still answering,
   * and stopped there, got no link until it moved again. Replay its last move.
   */
  const rehover = () => {
    const linkifier = (
      term as unknown as {
        _core?: {
          linkifier?: {
            _isMouseOut?: boolean;
            _lastMouseEvent?: MouseEvent;
            _lastBufferCell?: unknown;
            _handleMouseMove?: (e: MouseEvent) => void;
          };
        };
      }
    )._core?.linkifier;
    if (!linkifier?._lastMouseEvent || linkifier._isMouseOut) return;
    linkifier._lastBufferCell = undefined; // or the same cell is "no move"
    linkifier._handleMouseMove?.(linkifier._lastMouseEvent);
  };

  /** Counts the rows asked about, to tell an answer that comes too late. */
  let asked = 0;

  const provider = term.registerLinkProvider({
    provideLinks(bufferLineNumber, reply) {
      const turn = ++asked;
      let late = false;
      findLinks(bufferLineNumber, (links) => {
        // The pointer has gone to another row, whose links these are not.
        if (turn !== asked) return;
        reply(links);
        if (late) rehover();
      });
      late = true;
    },
  });

  function findLinks(bufferLineNumber: number, callback: (links: ILink[] | undefined) => void) {
    const buf = term.buffer.active;
    const cols = term.cols;
    const y = bufferLineNumber - 1; // 0-based buffer row
    const top = Math.max(0, y - WINDOW_ROWS);
    const bottom = Math.min(buf.length - 1, y + WINDOW_ROWS);
    const rows: RowCells[] = [];
    const underlined: boolean[][] = [];
    const wrapped: boolean[] = [];
    let declared: PathCandidate[] = [];
    for (let r = top; r <= bottom; r++) {
      const cells = rowCells(r);
      if (!cells) break;
      rows.push(cells.chars);
      underlined.push(cells.under);
      if (r === y) declared = findFileHyperlinks(cells.hrefs, r - top);
      // The window's first row starts a line even if it continues one above.
      wrapped.push(r > top && !!buf.getLine(r)?.isWrapped);
    }
    const here = y - top;
    const covers = (c: { start: { row: number }; end: { row: number } }) =>
      c.start.row <= here && here <= c.end.row;
    // Declared first: a stat request holds only so many paths.
    const found = [...declared, ...findPathCandidates(rows, wrapped, cols).filter(covers)];
    const runs = findUnderlinedRuns(rows, underlined).filter(covers);
    if (found.length === 0 && runs.length === 0) {
      callback(undefined);
      return;
    }
    if (runs.length === 0) {
      withCandidates(found);
      return;
    }
    const wanted = runs.map((r) => normalizeLabel(r.text));
    void labelsFor(wanted).then((known) => {
      // First, so a label wins over a bare file name in it (`app.py`) that
      // happens to name a file in the working directory too.
      const labelled: PathCandidate[] = [];
      runs.forEach((r, i) => {
        const target = known.get(wanted[i]);
        if (target) labelled.push({ start: r.start, end: r.end, paths: [target] });
      });
      withCandidates([...labelled, ...found]);
    });

    function withCandidates(candidates: PathCandidate[]) {
      if (candidates.length === 0) {
        callback(undefined);
        return;
      }
      const paths = [...new Set(candidates.flatMap((c) => c.paths))].slice(0, MAX_STAT_PATHS);
      if (paths.every((p) => lookup(p) !== undefined)) answer(candidates);
      else void ask(paths).then(() => answer(candidates));
    }

    function answer(candidates: PathCandidate[]) {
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
              hovered = { key: `file:${file.path}`, range, open: () => opts.open(file) };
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
    }
  }

  // OSC 8 links: xterm finds them and reports hover and leave; the click is
  // ours, as above. Left at xterm's default, a click that did get through
  // would also stop on a confirm() before opening.
  term.options.linkHandler = {
    activate: () => {},
    hover: (_e, url, range) => {
      hovered = { key: `url:${url}`, range, open: () => opts.openUrl(url) };
      setTitle(opts.urlTitle(url));
    },
    leave: (_e, _url, range) => {
      if (hovered?.range === range) {
        hovered = null;
        setTitle(null);
      }
    },
  };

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
    pressed = hovered.key;
    // Keep the press from the TUI's mouse reporting and from xterm's selection.
    e.preventDefault();
    e.stopPropagation();
    term.focus();
  };
  const onMouseUp = (e: MouseEvent) => {
    if (pressed === null) return;
    const key = pressed;
    pressed = null;
    if (e.button !== 0 || !hovered || hovered.key !== key || !inside(e, hovered.range)) return;
    hovered.open();
  };

  container.addEventListener("mousedown", onMouseDown, true);
  window.addEventListener("mouseup", onMouseUp, true);
  return {
    dispose() {
      asked++; // answers still on their way have no terminal to go to
      provider.dispose();
      term.options.linkHandler = null;
      container.removeEventListener("mousedown", onMouseDown, true);
      window.removeEventListener("mouseup", onMouseUp, true);
      setTitle(null);
      hovered = null;
    },
  };
}

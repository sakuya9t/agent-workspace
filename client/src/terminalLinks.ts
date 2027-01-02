import type { IBufferCell, IBufferRange, IDisposable, ILink, Terminal } from "@xterm/xterm";
import { MAX_STAT_PATHS, type HostFile } from "./api";
import {
  findFileHyperlinks,
  findPathCandidates,
  findUnderlinedRuns,
  normalizeLabel,
  pickLinks,
  type CellPos,
  type PathCandidate,
  type RowCells,
  type TextRun,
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
 * A file can be an OSC 8 hyperlink too: agy and Codex draw every Markdown link to
 * one as a `file://` hyperlink (Codex with its host's name in it), and Claude
 * Code as one to the path as written. xterm's provider only takes http and
 * https, and stays that way (nothing else may become a link unchecked). The
 * target is read from the cells here instead, and is asked about and opened like
 * a printed path.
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
 * A press can also come while xterm knows of no link: the TUI has just redrawn
 * the row (Claude Code underlines a path under the pointer), or the daemon is
 * still being asked. Passed on, it would open the TUI's own view of the file
 * beside the chat (Claude Code since 2.1.335, Codex in 0.180), which no setting
 * turns off alone. So a press reads the row for itself (`linkAt`), and while a
 * mouse-reporting TUI would get it and the answer is still out, it is held: then
 * it opens the link, or is played to the TUI.
 *
 * An older Codex (0.177) draws a Markdown link to a local file as its underlined
 * label, with no path and no hyperlink at all. For those the daemon reads the
 * label → path pairs from the agent's transcript (`files/links`), and underlined
 * text that matches a label is linked to that path like a printed one.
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
/** How long a press waits for the daemon to say whether it is on a link. */
const HOLD_MS = 1_500;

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
  /** Does `wanted` hold a label we don't know, and is the last fetch old enough
   *  to ask again? */
  const labelsDue = (wanted: string[]): boolean =>
    Date.now() - labelsAt > LABELS_RETRY_MS && !wanted.every((w) => labels.has(w));
  /** The labels, fetched again first if they are due. */
  const labelsFor = (wanted: string[]): Promise<Map<string, string>> => {
    if (!labelsDue(wanted)) return Promise.resolve(labels);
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
  /** The link a press landed on, until the release. */
  let pressed: HoveredLink | null = null;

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

  /** What row `y` (0-based) may link: the text around it, not yet asked about. */
  interface RowText {
    /** The buffer row that the candidates' row 0 is. */
    top: number;
    found: PathCandidate[];
    /** Underlined text, by the label it may be. */
    runs: { run: TextRun; label: string }[];
  }

  const readRow = (y: number): RowText => {
    const buf = term.buffer.active;
    const cols = term.cols;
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
    return {
      top,
      // Declared first: a stat request holds only so many paths.
      found: [...declared, ...findPathCandidates(rows, wrapped, cols).filter(covers)],
      runs: findUnderlinedRuns(rows, underlined)
        .filter(covers)
        .map((run) => ({ run, label: normalizeLabel(run.text) })),
    };
  };

  /** The row's candidates, with the labels known so far. Those come first, so a
   *  label wins over a bare file name in it (`app.py`) that happens to name a
   *  file in the working directory too. */
  const candidatesIn = (text: RowText): PathCandidate[] => {
    const labelled: PathCandidate[] = [];
    for (const { run, label } of text.runs) {
      const target = labels.get(label);
      if (target) labelled.push({ start: run.start, end: run.end, paths: [target] });
    }
    return [...labelled, ...text.found];
  };

  const pathsIn = (candidates: PathCandidate[]): string[] =>
    [...new Set(candidates.flatMap((c) => c.paths))].slice(0, MAX_STAT_PATHS);

  /** Ask the daemon whatever isn't known about the row. */
  const askAbout = (text: RowText): Promise<void> =>
    labelsFor(text.runs.map((r) => r.label)).then(() => ask(pathsIn(candidatesIn(text))));

  /** The row's links, going by `answer` for what each path names. */
  const linksIn = (
    text: RowText,
    answer: (path: string) => HostFile | null | undefined,
  ): { file: HostFile; link: HoveredLink }[] =>
    pickLinks(candidatesIn(text), term.cols, (p) => answer(p) ?? null).map(
      ({ candidate: c, file }) => ({
        file,
        link: {
          key: `file:${file.path}`,
          range: {
            start: { x: c.start.x + 1, y: text.top + c.start.row + 1 },
            end: { x: c.end.x + 1, y: text.top + c.end.row + 1 },
          },
          open: () => opts.open(file),
        },
      }),
    );

  function findLinks(bufferLineNumber: number, callback: (links: ILink[] | undefined) => void) {
    const text = readRow(bufferLineNumber - 1);
    if (text.found.length === 0 && text.runs.length === 0) {
      callback(undefined);
      return;
    }
    // Answered at once when all is known: until it is, there is no link.
    const known =
      !labelsDue(text.runs.map((r) => r.label)) &&
      pathsIn(candidatesIn(text)).every((p) => lookup(p) !== undefined);
    if (known) answer();
    else void askAbout(text).then(answer);

    function answer() {
      const links = linksIn(text, lookup);
      if (links.length === 0) {
        callback(undefined);
        return;
      }
      callback(
        links.map(({ file, link }) => ({
          range: link.range,
          text: file.path,
          decorations: { pointerCursor: true, underline: true },
          // The click is ours (see the module comment); xterm's own
          // activation would fire a second download, or none at all.
          activate: () => {},
          hover: () => {
            hovered = link;
            setTitle(opts.title(file));
          },
          leave: () => {
            if (hovered === link) {
              hovered = null;
              setTitle(null);
            }
          },
        })),
      );
    }
  }

  /** A cell as xterm's ranges count them: both from 1. */
  interface Cell {
    x: number;
    y: number;
  }

  const within = (cell: Cell, range: IBufferRange): boolean => {
    const at = cell.y * term.cols + cell.x;
    return (
      range.start.y * term.cols + range.start.x <= at && at <= range.end.y * term.cols + range.end.x
    );
  };

  /**
   * The file link at `cell`, found without xterm: null when there is none, a
   * promise when the daemon has to be asked first. A file it has confirmed
   * before still counts, however long ago: opening it asks again anyway.
   */
  const linkAt = (cell: Cell): HoveredLink | null | Promise<HoveredLink | null> => {
    const text = readRow(cell.y - 1);
    const pick = (answer: (path: string) => HostFile | null | undefined) =>
      linksIn(text, answer).find(({ link }) => within(cell, link.range))?.link ?? null;
    const hit = pick((p) => known.get(p)?.file);
    if (hit) return hit;
    const covers = (c: { start: CellPos; end: CellPos }) =>
      within(cell, {
        start: { x: c.start.x + 1, y: text.top + c.start.row + 1 },
        end: { x: c.end.x + 1, y: text.top + c.end.row + 1 },
      });
    const open =
      labelsDue(text.runs.filter((r) => covers(r.run)).map((r) => r.label)) ||
      pathsIn(candidatesIn(text).filter(covers)).some((p) => lookup(p) === undefined);
    return open ? askAbout(text).then(() => pick(lookup)) : null;
  };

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

  /** The cell the pointer of `e` is on. */
  const cellAt = (e: MouseEvent): Cell | null => {
    const r = term.element?.querySelector(".xterm-screen")?.getBoundingClientRect();
    if (!r || r.width <= 0 || r.height <= 0) return null;
    const x = Math.floor(((e.clientX - r.left) / r.width) * term.cols) + 1;
    const row = Math.floor(((e.clientY - r.top) / r.height) * term.rows);
    if (x < 1 || x > term.cols || row < 0 || row >= term.rows) return null;
    return { x, y: term.buffer.active.viewportY + row + 1 };
  };

  /** A press kept from the TUI until the daemon says whether it is on a link. */
  interface HeldPress {
    down: MouseEvent;
    cell: Cell;
    /** The release, if it came first. */
    up: MouseEvent | null;
    timer: number;
  }
  let held: HeldPress | null = null;
  /** True while a held event is being played to xterm, past the handlers here. */
  let replaying = false;

  const replay = (e: MouseEvent) => {
    replaying = true;
    try {
      // Not `e.target`: the row it was in may have been redrawn since.
      term.element?.querySelector(".xterm-screen")?.dispatchEvent(new MouseEvent(e.type, e));
    } finally {
      replaying = false;
    }
  };

  /** End the wait of `press`: on `link`, or, with none, as the TUI's own. */
  const settle = (press: HeldPress, link: HoveredLink | null) => {
    if (held !== press) return; // settled before
    held = null;
    window.clearTimeout(press.timer);
    if (link) {
      pressed = link;
      if (press.up) release(press.up);
      return;
    }
    replay(press.down);
    if (press.up) replay(press.up);
  };

  const release = (e: MouseEvent) => {
    const link = pressed;
    pressed = null;
    const cell = cellAt(e);
    if (e.button !== 0 || !link || !cell) return;
    // Where it was pressed, or wherever a redraw has put the same link since.
    const same = hovered?.key === link.key && within(cell, hovered.range);
    if (same || within(cell, link.range)) link.open();
  };

  const onMouseDown = (e: MouseEvent) => {
    if (replaying) return;
    // The first click of a double click is still waiting: the TUI's, in order.
    if (held) settle(held, null);
    // Shift (and Option on a Mac) is the force-selection gesture: a drag that
    // starts on a path must still be able to select it.
    if (e.button !== 0 || e.shiftKey || e.altKey) return;
    const cell = cellAt(e);
    if (!cell) return;
    const link = hovered && within(cell, hovered.range) ? hovered : linkAt(cell);
    if (!link) return;
    if (link instanceof Promise) {
      // Without mouse reporting there is no TUI to keep it from, only xterm's
      // selection, which must not wait.
      if (term.modes.mouseTrackingMode === "none") return;
      const press: HeldPress = {
        down: e,
        cell,
        up: null,
        timer: window.setTimeout(() => settle(press, null), HOLD_MS),
      };
      held = press;
      void link.then((l) => settle(press, l));
    } else {
      pressed = link;
    }
    // Keep the press from the TUI's mouse reporting and from xterm's selection.
    e.preventDefault();
    e.stopPropagation();
    term.focus();
  };
  const onMouseMove = (e: MouseEvent) => {
    if (!held || held.up) return;
    const cell = cellAt(e);
    // A drag is no click on a link: the TUI's from here on, this move included.
    if (cell?.x !== held.cell.x || cell.y !== held.cell.y) settle(held, null);
  };
  const onMouseUp = (e: MouseEvent) => {
    if (replaying || e.button !== 0) return;
    if (held) held.up ??= e;
    else release(e);
  };

  container.addEventListener("mousedown", onMouseDown, true);
  window.addEventListener("mousemove", onMouseMove, true);
  window.addEventListener("mouseup", onMouseUp, true);
  return {
    dispose() {
      asked++; // answers still on their way have no terminal to go to
      provider.dispose();
      term.options.linkHandler = null;
      container.removeEventListener("mousedown", onMouseDown, true);
      window.removeEventListener("mousemove", onMouseMove, true);
      window.removeEventListener("mouseup", onMouseUp, true);
      if (held) window.clearTimeout(held.timer);
      held = null;
      setTitle(null);
      hovered = null;
    },
  };
}

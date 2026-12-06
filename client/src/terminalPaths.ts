/**
 * Finding file paths in terminal rows: the pure half of the terminal's
 * host-file links (`terminalLinks.ts` is the xterm glue).
 *
 * The output is *candidates*, not links. Text that looks like a path is
 * everywhere in an agent's output (`/api/sessions/:id`, `e.g.`, `Node.js`), so
 * nothing here decides what is real; the daemon is asked which candidates name
 * files, and only those get a link. That keeps these rules simple. They only
 * have to make sure a real path shows up among the candidates, spelled the way
 * the daemon can resolve it.
 *
 * The hard case is a path a TUI wrapped itself. A plain shell writes past the
 * edge and xterm soft-wraps the line (`isWrapped`), so joining those rows is
 * enough. Claude Code and Codex lay out their own text: a long path is cut at
 * the last column and continued on the next row after the list's indentation,
 * as two unrelated rows as far as the terminal knows:
 *
 *     - /tmp/claude-1000/…/0469b813-cd7c-4919-a711-9dfa0│  (row ends at the edge)
 *       c2d42bb/scratchpad/shots/menu.png               │
 *
 * So a token that touches the right edge is also offered joined with the first
 * token of the next row (and the next, for a path three rows long). A word that
 * happened to fill its row joins with an unrelated word just the same, which
 * is why the unjoined tokens are offered too and the caller keeps whichever
 * spelling names a file (see `pickLinks`).
 */

/** One terminal row, one entry per cell: the cell's characters, `" "` for an
 *  empty cell, `""` for the right half of a wide character. */
export type RowCells = string[];

/** A cell in the row window: 0-based column, index into the window's rows. */
export interface CellPos {
  x: number;
  row: number;
}

export interface PathCandidate {
  /** First and last cell of the printed text, inclusive. */
  start: CellPos;
  end: CellPos;
  /** Spellings to ask the daemon about, best first. */
  paths: string[];
}

/** Longest path worth asking about; the daemon refuses longer ones anyway. */
const MAX_PATH_LEN = 4096;

/** How many rows one path may be wrapped across and still be found. */
const MAX_JOIN_ROWS = 8;

/** Characters that end a path: brackets, quotes and Markdown/TUI punctuation
 *  around one, and box drawing (`│`, `─`, `╭`) from a TUI frame. `,` and `;`
 *  separate lists of paths far more often than they appear inside one. */
const SEPARATORS = new Set(Array.from("\"'`<>()[]{}|=,;"));

/** Stripped from the end of a token: sentence punctuation after a path, and
 *  Markdown emphasis (`**menu.png**`) on either side. */
const TRAILING = new Set(Array.from(".,:;!?*"));
const LEADING = new Set(["*"]);

function isSeparatorChar(ch: string): boolean {
  if (/^\s$/u.test(ch) || SEPARATORS.has(ch)) return true;
  const c = ch.codePointAt(0) ?? 0;
  return c >= 0x2500 && c <= 0x259f; // box drawing + block elements
}

/** Whether a cell continues a path token. The right half of a wide character
 *  (`""`) belongs to the character on its left. */
function isTokenCell(cell: string): boolean {
  return cell === "" || !isSeparatorChar(cell);
}

interface Cell {
  ch: string;
  x: number;
  row: number;
}

/** A run of token cells, in reading order. */
type Token = Cell[];

/** Rows joined by the terminal's own soft wrap, as one sequence of cells. */
interface LogicalLine {
  cells: Cell[];
  lastRow: number;
}

function logicalLines(rows: RowCells[], wrapped: boolean[]): LogicalLine[] {
  const lines: LogicalLine[] = [];
  rows.forEach((row, r) => {
    const cells = row.map((ch, x) => ({ ch, x, row: r }));
    const prev = lines[lines.length - 1];
    if (wrapped[r] && prev) {
      prev.cells.push(...cells);
      prev.lastRow = r;
    } else {
      lines.push({ cells, lastRow: r });
    }
  });
  return lines;
}

interface LineTokens {
  tokens: Token[];
  /** The line's last token ends in its last row's last column. */
  endsAtEdge: boolean;
  /** Only whitespace precedes the line's first token. */
  firstIsLeading: boolean;
}

function tokenize(line: LogicalLine, cols: number): LineTokens {
  const tokens: Token[] = [];
  let cur: Token = [];
  let firstIsLeading = true;
  let sawSeparator = false;
  for (const c of line.cells) {
    if (isTokenCell(c.ch)) {
      if (cur.length === 0 && tokens.length === 0 && sawSeparator) firstIsLeading = false;
      cur.push(c);
    } else {
      if (cur.length) tokens.push(cur);
      else if (tokens.length === 0 && !/^\s$/u.test(c.ch)) sawSeparator = true;
      cur = [];
    }
  }
  if (cur.length) tokens.push(cur);
  const last = tokens[tokens.length - 1]?.at(-1);
  return {
    tokens,
    endsAtEdge: !!last && last.row === line.lastRow && last.x === cols - 1,
    firstIsLeading: tokens.length > 0 && firstIsLeading,
  };
}

/** Drop surrounding punctuation cells, so the link covers the path alone. */
function trim(token: Token): Token {
  let s = 0;
  let e = token.length;
  while (s < e && LEADING.has(token[s].ch)) s++;
  while (e > s && TRAILING.has(token[e - 1].ch)) e--;
  return token.slice(s, e);
}

/** `file:///tmp/a%20b.png` → `/tmp/a b.png`; anything else unchanged. */
function fromFileUrl(text: string): string | null {
  if (!/^file:\/\//i.test(text)) return text;
  let rest = text.slice("file://".length);
  if (/^localhost\//i.test(rest)) rest = rest.slice("localhost".length);
  if (!rest.startsWith("/")) return null; // file://host/… names another machine
  // file:///C:/x is a Windows drive path.
  if (/^\/[A-Za-z]:[/\\]/.test(rest)) rest = rest.slice(1);
  try {
    return decodeURIComponent(rest);
  } catch {
    return rest;
  }
}

/** Could this be a path at all? Generous on purpose — the daemon decides. */
export function looksLikePath(p: string): boolean {
  if (p.length < 2 || p.length > MAX_PATH_LEN) return false;
  if (p.includes("://") || p.startsWith("-")) return false;
  // Something besides separators and dots (`/`, `..`, `//` are not files).
  if (!/[^/\\.~]/.test(p)) return false;
  if (p.includes("/") || p.includes("\\")) return true;
  // A bare name needs an extension that starts with a letter: `README.md`,
  // `menu.png` — not `1.5` or `v2.0`.
  return /^[^:]*\.[A-Za-z][A-Za-z0-9_-]{0,9}$/.test(p);
}

/** The spellings of one printed token worth asking about, best first. */
function spellings(text: string): string[] {
  const path = fromFileUrl(text);
  if (path === null) return [];
  const out = [path];
  // `src/main.rs:42` / `src/main.rs:42:7` — a location, not part of the name.
  // Kept second so a file whose name really ends in `:42` still wins.
  const located = path.match(/^(.+?)(?::\d+){1,2}$/);
  if (located) out.push(located[1]);
  return out.filter(looksLikePath);
}

function candidate(cells: Cell[]): PathCandidate | null {
  const token = trim(cells);
  if (token.length === 0) return null;
  const paths = spellings(token.map((c) => c.ch).join(""));
  if (paths.length === 0) return null;
  const first = token[0];
  const last = token[token.length - 1];
  return {
    start: { x: first.x, row: first.row },
    end: { x: last.x, row: last.row },
    paths,
  };
}

/**
 * Every token in `rows` that could be a path, and every way a TUI-wrapped one
 * could join across rows. `wrapped[i]` says row `i` continues row `i - 1` by
 * the terminal's own soft wrap; `cols` is the terminal width.
 */
export function findPathCandidates(
  rows: RowCells[],
  wrapped: boolean[],
  cols: number,
): PathCandidate[] {
  const lines = logicalLines(rows, wrapped).map((l) => tokenize(l, cols));
  const out: PathCandidate[] = [];
  lines.forEach((line, i) => {
    for (const t of line.tokens) {
      const c = candidate(t);
      if (c) out.push(c);
    }
    if (!line.endsAtEdge) return;
    // A token cut at the edge: try it joined with each following row's
    // leading token, for as long as each of those runs to the edge in turn.
    let joined = line.tokens[line.tokens.length - 1];
    for (let j = i + 1; j < lines.length && j <= i + MAX_JOIN_ROWS; j++) {
      const next = lines[j];
      if (!next.firstIsLeading) break;
      // The untrimmed cells: punctuation mid-path (a `.` before an extension
      // cut at the edge) is part of the path once the rows are joined.
      joined = [...joined, ...next.tokens[0]];
      const c = candidate(joined);
      if (c) out.push(c);
      if (next.tokens.length !== 1 || !next.endsAtEdge) break;
    }
  });
  return out;
}

/** Position of a cell in reading order, for comparing spans. */
const linear = (p: CellPos, cols: number) => p.row * cols + p.x;

/**
 * Keep the candidates that name files, one link per stretch of text: where two
 * overlap (a joined spelling and its pieces), the longer wins, because the
 * daemon has just confirmed the rows really do belong together. `resolve`
 * returns what the daemon said about one spelling, or null for "no file".
 */
export function pickLinks<T>(
  candidates: PathCandidate[],
  cols: number,
  resolve: (path: string) => T | null,
): { candidate: PathCandidate; path: string; file: T }[] {
  const hits: { candidate: PathCandidate; path: string; file: T }[] = [];
  for (const c of candidates) {
    for (const path of c.paths) {
      const file = resolve(path);
      if (file !== null) {
        hits.push({ candidate: c, path, file });
        break;
      }
    }
  }
  const len = (c: PathCandidate) => linear(c.end, cols) - linear(c.start, cols);
  hits.sort((a, b) => len(b.candidate) - len(a.candidate));
  const kept: typeof hits = [];
  for (const h of hits) {
    const s = linear(h.candidate.start, cols);
    const e = linear(h.candidate.end, cols);
    const overlaps = kept.some(
      (k) => s <= linear(k.candidate.end, cols) && linear(k.candidate.start, cols) <= e,
    );
    if (!overlaps) kept.push(h);
  }
  return kept;
}

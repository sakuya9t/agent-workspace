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
 * Codex instead breaks a long path after a `/` or `-` wherever the next piece
 * won't fit, short of the edge:
 *
 *     /home/…/assets/momo-vroid-starter-pack/references/momo-      │
 *     front.png                                                    │
 *
 * So a token that was cut like that is also offered joined with the first
 * token of the next row (and the next, for a path three rows long). A word that
 * happened to fill its row joins with an unrelated word just the same, which
 * is why the unjoined tokens are offered too and the caller keeps whichever
 * spelling names a file (see `pickLinks`).
 *
 * A path with spaces in it (`reports/TTS landscape and Chinese dialects.md`)
 * is several tokens, and where it starts and ends can't be read off the text.
 * So runs of words one space apart are offered too, each run that ends in a
 * file name and holds a `/` (or sits between quotes), after all the single
 * tokens. A TUI wraps such a path at a space like any other text, so a run may
 * also go on to the next row when that row's first word could not have fitted
 * at the end of this one.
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

/** Most space-separated words one path may have and still be found. */
const MAX_PATH_WORDS = 8;

/** Columns a TUI may leave free at the right edge when it wraps a word to the
 *  next row (Claude Code fills to the last column; others keep a margin). */
const WRAP_SLACK = 4;

/** Quotes that may delimit a path with spaces: `"…"`, `'…'` (`ls`), `` `…` ``. */
const QUOTES = new Set(["\"", "'", "`"]);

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
  cells: Cell[];
  lastRow: number;
  tokens: Token[];
  /** Index in `cells` of each token's first cell. */
  starts: number[];
  /** The line's last token ends in its last row's last column. */
  endsAtEdge: boolean;
  /** Only whitespace precedes the line's first token. */
  firstIsLeading: boolean;
}

const isBlank = (ch: string) => /^\s$/u.test(ch);

function tokenize(line: LogicalLine, cols: number): LineTokens {
  const tokens: Token[] = [];
  const starts: number[] = [];
  let cur: Token = [];
  let firstIsLeading = true;
  let sawSeparator = false;
  line.cells.forEach((c, i) => {
    if (isTokenCell(c.ch)) {
      if (cur.length === 0 && tokens.length === 0 && sawSeparator) firstIsLeading = false;
      if (cur.length === 0) starts.push(i);
      cur.push(c);
    } else {
      if (cur.length) tokens.push(cur);
      else if (tokens.length === 0 && !isBlank(c.ch)) sawSeparator = true;
      cur = [];
    }
  });
  if (cur.length) tokens.push(cur);
  const last = tokens[tokens.length - 1]?.at(-1);
  return {
    cells: line.cells,
    lastRow: line.lastRow,
    tokens,
    starts,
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
    // A token a TUI cut: try it joined with each following row's leading
    // token, for as long as each of those was cut in turn.
    let joined = line.tokens[line.tokens.length - 1];
    for (let j = i + 1; j < lines.length && j <= i + MAX_JOIN_ROWS; j++) {
      if (!cutInto(lines[j - 1], lines[j], cols)) break;
      const next = lines[j];
      // The untrimmed cells: punctuation mid-path (a `.` before an extension
      // cut at the edge) is part of the path once the rows are joined.
      joined = [...joined, ...next.tokens[0]];
      const c = candidate(joined);
      if (c) out.push(c);
      if (next.tokens.length !== 1) break;
    }
  });
  // Last, so that when a line holds more spellings than one stat request
  // carries, these are the ones left out.
  out.push(...spacedCandidates(lines, cols));
  return out;
}

/** Where a run of words may stop: a file name, so an extension (and maybe a
 *  `:line[:col]` location after it). */
const FILE_END = /\.[A-Za-z][A-Za-z0-9_-]{0,9}(?::\d+){0,2}$/;

/** A space the TUI wrapped away between two rows. */
const WRAPPED_SPACE: Cell = { ch: " ", x: -1, row: -1 };

const textOf = (cells: Cell[]) => cells.map((c) => c.ch).join("");

/** Index in `line.cells` just past token `k`. */
const endOf = (line: LineTokens, k: number) => line.starts[k] + line.tokens[k].length;

/** Can a path go on across the space between `left` and `right`? Not after
 *  sentence punctuation (`done. Next`) or a `:line` location (`a.rs:42 and`),
 *  into emphasis (`see **a.md**`), or into a word that starts a path of its
 *  own (`in /tmp/a b.md`). */
function mayContinue(left: Token, right: Token): boolean {
  const r0 = right[0].ch;
  return (
    !TRAILING.has(left[left.length - 1].ch) &&
    !/:\d+$/.test(textOf(left)) &&
    !LEADING.has(r0) &&
    r0 !== "/" &&
    !(r0 === "~" && right[1]?.ch === "/")
  );
}

/** Did a TUI wrap `next`'s first word down from the end of `line`? Only if
 *  nothing but blanks follows `line`'s last token and that word (up to the
 *  next blank, as the TUI measured it) would not have fitted after it. */
function wrapsWordTo(line: LineTokens, next: LineTokens, cols: number): boolean {
  if (!next.firstIsLeading) return false;
  const k = line.tokens.length - 1;
  const last = line.tokens[k]?.at(-1);
  if (!last || last.row !== line.lastRow) return false;
  if (!line.cells.slice(endOf(line, k)).every((c) => isBlank(c.ch))) return false;
  let word = 0;
  for (let i = next.starts[0]; i < next.cells.length && !isBlank(next.cells[i].ch); i++) word++;
  return cols - 1 - last.x < 1 + word + WRAP_SLACK;
}

/** Characters a line breaker may break a word after: Codex wraps a long path
 *  after a `/` or `-` (Unicode line breaking), wherever the next piece won't fit. */
const BREAK_AFTER = new Set(["/", "-", "\\"]);

/** Was `line`'s last token cut by a TUI and continued as `next`'s first one?
 *  Either it runs into the last column (cut mid-word, as Claude Code does), or
 *  it ends where a line breaker may break inside a word and `next`'s first
 *  word would not have fitted after it (Codex, which also leaves the last
 *  column or two empty). */
function cutInto(line: LineTokens, next: LineTokens, cols: number): boolean {
  if (!next.firstIsLeading) return false;
  if (line.endsAtEdge) return true;
  const last = line.tokens[line.tokens.length - 1]?.at(-1);
  return !!last && BREAK_AFTER.has(last.ch) && wrapsWordTo(line, next, cols);
}

/**
 * Paths with spaces in them: runs of up to `MAX_PATH_WORDS` tokens one space
 * apart, on one line or wrapped onto the next, that end in a file name and
 * either hold a `/` or `\` or are exactly what a pair of quotes encloses. A
 * bare run (`TTS landscape.md` in prose) could start at any word before it,
 * so only quotes make one worth asking about.
 */
function spacedCandidates(lines: LineTokens[], cols: number): PathCandidate[] {
  const out: PathCandidate[] = [];

  /** The run from token `sk` of line `si` to token `k` of line `i` sits
   *  between two of the same quote. */
  const quoted = (si: number, sk: number, i: number, k: number) => {
    const before = lines[si].cells[lines[si].starts[sk] - 1]?.ch;
    return before !== undefined && QUOTES.has(before) && before === lines[i].cells[endOf(lines[i], k)]?.ch;
  };

  /** Extend the run in `cells`, which started at token `sk` of line `si` and
   *  now ends at token `k` of line `i`. */
  const walk = (si: number, sk: number, i: number, k: number, cells: Cell[], words: number, spaced: boolean) => {
    if (spaced) {
      const text = textOf(trim(cells));
      if (FILE_END.test(text) && (/[/\\]/.test(text) || quoted(si, sk, i, k))) {
        const c = candidate(cells);
        if (c) out.push(c);
      }
    }
    if (words >= MAX_PATH_WORDS) return;
    const line = lines[i];
    const tok = line.tokens[k];
    if (k + 1 < line.tokens.length) {
      const gap = endOf(line, k);
      const right = line.tokens[k + 1];
      if (line.starts[k + 1] === gap + 1 && line.cells[gap].ch === " " && mayContinue(tok, right)) {
        walk(si, sk, i, k + 1, [...cells, line.cells[gap], ...right], words + 1, true);
      }
      return;
    }
    const next = lines[i + 1];
    if (!next?.firstIsLeading || i + 1 - si > MAX_JOIN_ROWS) return;
    const head = next.tokens[0];
    // Cut mid-word (the first pass's join), or wrapped at a space. A word
    // that ends in the last column could be either.
    if (cutInto(line, next, cols)) walk(si, sk, i + 1, 0, [...cells, ...head], words, spaced);
    if (wrapsWordTo(line, next, cols) && mayContinue(tok, head)) {
      walk(si, sk, i + 1, 0, [...cells, WRAPPED_SPACE, ...head], words + 1, true);
    }
  };

  lines.forEach((line, i) =>
    line.tokens.forEach((tok, k) => {
      if (trim(tok).length > 0) walk(i, k, i, k, tok, 1, false);
    }),
  );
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

/** A stretch of text on screen: first and last cell, inclusive. */
export interface TextRun {
  start: CellPos;
  end: CellPos;
  text: string;
}

/** How many rows one underlined label may be wrapped across. */
const MAX_LABEL_ROWS = 3;

/** A label as both sides compare it: whitespace collapsed. */
export const normalizeLabel = (s: string) => s.trim().replace(/\s+/gu, " ");

/**
 * Underlined text in `rows` (`underlined[r][x]` per cell), where a TUI shows
 * a link by its label alone: Codex draws `[front view](refs/front.png)` as an
 * underlined "front view" and never prints the path (see the daemon's
 * `plugins/file_links.rs`). The caller looks each run up among the session's
 * link labels.
 *
 * A single blank between underlined cells is the label's own space. A label
 * the TUI wrapped is offered joined across rows, when its first part ends its
 * row's text and the rest starts the next row's, as well as in pieces: two
 * labels that each fill a row look the same.
 */
export function findUnderlinedRuns(rows: RowCells[], underlined: boolean[][]): TextRun[] {
  type Seg = TextRun & { opensRow: boolean; endsRow: boolean };
  const segs: Seg[] = [];
  rows.forEach((row, r) => {
    let cur: Seg | null = null;
    let gap = 0;
    let sawText = false;
    const flush = () => {
      if (cur) segs.push(cur);
      cur = null;
      gap = 0;
    };
    row.forEach((ch, x) => {
      if (ch === "") {
        // The right half of a wide character goes with its left half.
        if (cur && gap === 0) cur.end = { x, row: r };
        return;
      }
      if (isBlank(ch)) {
        if (cur) gap++;
        return;
      }
      if (underlined[r]?.[x]) {
        if (cur && gap <= 1) {
          cur.text += " ".repeat(gap) + ch;
          cur.end = { x, row: r };
        } else {
          flush();
          cur = { start: { x, row: r }, end: { x, row: r }, text: ch, opensRow: !sawText, endsRow: false };
        }
        gap = 0;
      } else {
        flush();
      }
      sawText = true;
    });
    // Still open: only blanks follow it.
    if (cur) (cur as Seg).endsRow = true;
    flush();
  });

  const out: TextRun[] = segs.map(({ start, end, text }) => ({ start, end, text }));
  segs.forEach((seg, i) => {
    let joined: TextRun = { start: seg.start, end: seg.end, text: seg.text };
    let last = seg;
    for (let n = 1; n < MAX_LABEL_ROWS && last.endsRow; n++) {
      const next = segs.slice(i + 1).find((s) => s.start.row === last.end.row + 1 && s.opensRow);
      if (!next) break;
      joined = { start: joined.start, end: next.end, text: `${joined.text} ${next.text}` };
      out.push(joined);
      last = next;
    }
  });
  return out;
}

import assert from "node:assert/strict";
import { findPathCandidates, looksLikePath, pickLinks } from "./src/terminalPaths.ts";

let failures = 0;
function check(name, fn) {
  try {
    fn();
    console.log(`  ok  - ${name}`);
  } catch (e) {
    failures++;
    console.log(`  FAIL- ${name}\n        ${e.message}`);
  }
}

/** A row of `cols` cells from plain text; `wide` chars take two cells. */
function row(text, cols, wide = new Set()) {
  const cells = [];
  for (const ch of text) {
    cells.push(ch);
    if (wide.has(ch)) cells.push("");
  }
  assert.ok(cells.length <= cols, `row longer than ${cols}: ${text}`);
  while (cells.length < cols) cells.push(" ");
  return cells;
}

const pathsOf = (cands) => cands.map((c) => c.paths);
/** Resolve the way the daemon would, against a fixed set of real files. */
const files = (...real) => (p) => (real.includes(p) ? { path: p } : null);

// ── exactly what Claude Code printed in session 12c4779e (127 columns) ──────

const COLS = 127;
const head = "/tmp/claude-1000/-home-sakuya--local-share-asm-worktrees-12c4779e-9621-4c14-aafd-daff2cbc2d9d/0469b813-cd7c-4919-a711-9dfa0";
const full = head + "c2d42bb/scratchpad/shots/overlay3.png";
const claudeRows = [
  row("  Screenshots from the headless checks:", COLS),
  row("  - " + head, COLS),
  row("    c2d42bb/scratchpad/shots/overlay3.png", COLS),
  row("", COLS),
];

check("Claude's hard-wrapped path is offered joined across the two rows", () => {
  const cands = findPathCandidates(claudeRows, [false, false, false, false], COLS);
  const joined = cands.find((c) => c.paths[0] === full);
  assert.ok(joined, JSON.stringify(pathsOf(cands)));
  assert.deepEqual(joined.start, { x: 4, row: 1 });
  assert.deepEqual(joined.end, { x: 4 + "c2d42bb/scratchpad/shots/overlay3.png".length - 1, row: 2 });
});

check("…and the joined spelling wins over its pieces once it names a file", () => {
  const cands = findPathCandidates(claudeRows, [false, false, false, false], COLS);
  const links = pickLinks(cands, COLS, files(full));
  assert.equal(links.length, 1);
  assert.equal(links[0].path, full);
});

check("a word that merely fills its row doesn't swallow the next one", () => {
  const cols = 20;
  // The sentence's full stop lands exactly in the last column.
  const rows = [row("see /tmp/x/menu.png.", cols), row("and more text", cols)];
  const cands = findPathCandidates(rows, [false, false], cols);
  // The join is still offered — only the daemon can say it's wrong.
  assert.ok(cands.some((c) => c.paths[0] === "/tmp/x/menu.png.and"), JSON.stringify(pathsOf(cands)));
  const links = pickLinks(cands, cols, files("/tmp/x/menu.png"));
  assert.equal(links.length, 1);
  assert.equal(links[0].path, "/tmp/x/menu.png");
  assert.deepEqual(links[0].candidate.start, { x: 4, row: 0 });
  assert.deepEqual(links[0].candidate.end, { x: 18, row: 0 });
});

check("a path wrapped over three TUI rows is still found", () => {
  const cols = 12;
  const p = "/aaaaaaaaa/bbbbbbbbbb/cc.png"; // 10 + 10 + 8 cells
  const rows = [row("- " + p.slice(0, 10), cols), row("  " + p.slice(10, 20), cols), row("  " + p.slice(20), cols)];
  const cands = findPathCandidates(rows, [false, false, false], cols);
  assert.ok(pathsOf(cands).some((ps) => ps[0] === p), JSON.stringify(pathsOf(cands)));
});

check("a terminal soft wrap (isWrapped) joins without any indentation", () => {
  const cols = 10;
  const p = "/tmp/abc/defgh.txt";
  const rows = [row(p.slice(0, 10), cols), row(p.slice(10), cols)];
  const cands = findPathCandidates(rows, [false, true], cols);
  assert.deepEqual(pathsOf(cands), [[p]]);
});

check("a TUI frame's borders are not part of the path", () => {
  const cols = 30;
  const cands = findPathCandidates([row("│ Wrote /tmp/out/r.pdf │", cols)], [false], cols);
  assert.deepEqual(pathsOf(cands), [["/tmp/out/r.pdf"]]);
});

check("a continuation inside a frame is not joined to the row above", () => {
  const cols = 13;
  const framed = row("│ ghi.png", cols);
  framed[cols - 1] = "│";
  const rows = [row("│ /tmp/abcdef", cols), framed];
  const cands = findPathCandidates(rows, [false, false], cols);
  assert.ok(!pathsOf(cands).some((ps) => ps[0] === "/tmp/abcdefghi.png"));
});

check("punctuation, Markdown and quoting around a path are dropped", () => {
  const cols = 80;
  const cands = findPathCandidates(
    [row("Open **docs/report.md**, `shots/menu.png` and (out/a.csv). Also \"~/x/y.log\":", cols)],
    [false],
    cols,
  );
  assert.deepEqual(pathsOf(cands).filter((p) => p[0].includes("/")), [
    ["docs/report.md"],
    ["shots/menu.png"],
    ["out/a.csv"],
    ["~/x/y.log"],
  ]);
});

check("a :line[:col] location is tried as the file it points into", () => {
  const cols = 40;
  const cands = findPathCandidates([row("at src/main.rs:42:7 and Cargo.toml:3", cols)], [false], cols);
  assert.deepEqual(pathsOf(cands), [
    ["src/main.rs:42:7", "src/main.rs"],
    // A bare name never has a colon in it, so only the stripped spelling.
    ["Cargo.toml"],
  ]);
});

check("file:// URLs are decoded to the host path", () => {
  const cols = 60;
  const cands = findPathCandidates([row("file:///tmp/a%20b/c.png file://localhost/x/y.txt", cols)], [false], cols);
  assert.deepEqual(pathsOf(cands), [["/tmp/a b/c.png"], ["/x/y.txt"]]);
  const remote = findPathCandidates([row("file://otherhost/x/y.txt", cols)], [false], cols);
  assert.deepEqual(pathsOf(remote), []);
});

check("wide characters keep the link on the right cells", () => {
  const cols = 30;
  const cands = findPathCandidates([row("  /home/u/文档/a.png", cols, new Set(["文", "档"]))], [false], cols);
  assert.deepEqual(pathsOf(cands), [["/home/u/文档/a.png"]]);
  // 2 + "/home/u/" (8) + 2 wide chars (4 cells) + "/a.png" (6) = last cell 19
  assert.deepEqual(cands[0].start, { x: 2, row: 0 });
  assert.deepEqual(cands[0].end, { x: 19, row: 0 });
});

check("prose that can't be a path is never asked about", () => {
  for (const s of ["1.5", "v2.0", "-rf", "--out", "https://x.com/a.png", "/", "..", "~", "a", ":"]) {
    assert.equal(looksLikePath(s), false, s);
  }
  for (const s of ["README.md", "menu.png", "/tmp/x", "~/a", "./x", "C:\\Users\\me\\a.txt", "a/b"]) {
    assert.equal(looksLikePath(s), true, s);
  }
});

check("URLs are left alone", () => {
  const cols = 60;
  const cands = findPathCandidates([row("see https://example.com/docs/a.png now", cols)], [false], cols);
  assert.deepEqual(pathsOf(cands), []);
});

if (failures) {
  console.log(`\n${failures} failure(s)`);
  process.exit(1);
}
console.log("\nterminalPaths: all ok");

import assert from "node:assert/strict";
import {
  findFileHyperlinks,
  findPathCandidates,
  findUnderlinedRuns,
  looksLikePath,
  pickLinks,
} from "./src/terminalPaths.ts";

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
  // The words-with-spaces spellings come after these (see below); a location
  // only ever ends one, so `…:42:7 and Cargo.toml` is not among them.
  assert.deepEqual(pathsOf(cands), [
    ["src/main.rs:42:7", "src/main.rs"],
    // A bare name never has a colon in it, so only the stripped spelling.
    ["Cargo.toml"],
    ["at src/main.rs:42:7", "at src/main.rs"],
  ]);
});

check("file:// URLs are decoded to the host path", () => {
  const cols = 60;
  const cands = findPathCandidates([row("file:///tmp/a%20b/c.png file://localhost/x/y.txt", cols)], [false], cols);
  assert.deepEqual(pathsOf(cands), [["/tmp/a b/c.png"], ["/x/y.txt"]]);
});

check("a file:// URL that names a host is left for the daemon to judge", () => {
  const cols = 70;
  const cands = findPathCandidates([row("file://debian/x/my%20y.txt file://debian/x/a.rs:42 file://debian", cols)], [false], cols);
  assert.deepEqual(pathsOf(cands).slice(0, 2), [
    ["file://debian/x/my%20y.txt"],
    ["file://debian/x/a.rs:42", "file://debian/x/a.rs"],
  ]);
  assert.ok(!pathsOf(cands).flat().includes("file://debian"));
});

check("wide characters keep the link on the right cells", () => {
  const cols = 30;
  const cands = findPathCandidates([row("  /home/u/文档/a.png", cols, new Set(["文", "档"]))], [false], cols);
  assert.deepEqual(cands[0].paths, ["/home/u/文档/a.png"]);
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

// ── what Codex printed in session 66209ac8 (127 columns) ────────────────────

const codexDir = "/home/sakuya/.local/share/asm/worktrees/66209ac8-f86d-4c37-9feb-0bb225708bf1/assets/momo-vroid-starter-pack/";
const codexFront = codexDir + "references/momo-front.png";

check("Codex's path broken after a hyphen, short of the edge, is joined", () => {
  const cols = 127;
  // Codex left the last column empty and moved `front.png` down whole.
  const rows = [
    row("• Front reference", cols),
    row(" ", cols),
    row("  " + codexDir + "references/momo-", cols),
    row("  front.png", cols),
    row("", cols),
    row("  Back reference", cols),
  ];
  assert.equal(rows[2].lastIndexOf("-"), cols - 2, "ends one column short of the edge");
  assert.deepEqual(onlyLink(rows, cols, codexFront), [codexFront, { x: 2, row: 2 }, { x: 2 + "front.png".length - 1, row: 3 }]);
});

check("…and one broken after a slash", () => {
  const cols = 127;
  const rows = [row("  xdg-open " + codexDir, cols), row("  references/momo-front.png", cols)];
  assert.equal(onlyLink(rows, cols, codexFront)[0], codexFront);
});

check("a slash or hyphen that ends a row with room to spare joins nothing", () => {
  const cols = 60;
  // `next` would have fitted after `src/`, so the TUI didn't break there.
  const rows = [row("  files in src/", cols), row("  next.png is unrelated", cols)];
  const cands = findPathCandidates(rows, [false, false], cols);
  assert.ok(!pathsOf(cands).some((p) => p[0] === "src/next.png"), JSON.stringify(pathsOf(cands)));
});

// ── paths with spaces: what Claude Code printed in session 1eaa9c04 ─────────

const spaced =
  "/home/sakuya/.local/share/asm/worktrees/1eaa9c04-0dcb-4302-b627-462c32394d4c/reports/TTS landscape and Chinese dialects.md";

/**
 * Word-wrap `text` to `width` the way Ink's wrap-ansi does (`hard: true,
 * trim: false`): break at spaces, leaving the space at the end of the row, and
 * cut a word longer than a whole row at the row's end.
 */
function wrapLikeInk(text, width) {
  const rows = [""];
  const cur = () => rows[rows.length - 1];
  text.split(" ").forEach((word, i) => {
    if (i > 0) {
      if (cur().length >= width) rows.push("");
      rows[rows.length - 1] += " ";
    }
    if (word.length > width) {
      const room = width - cur().length;
      if (Math.floor((word.length - 1) / width) < 1 + Math.floor((word.length - room - 1) / width)) rows.push("");
      for (const ch of word) {
        if (cur().length >= width) rows.push("");
        rows[rows.length - 1] += ch;
      }
      return;
    }
    if (cur().length + word.length > width && cur().length > 0) rows.push("");
    rows[rows.length - 1] += word;
  });
  return rows;
}

/** Claude Code's reply text: two columns of indent, wrapped to the edge. */
const claudeReply = (text, cols) => wrapLikeInk(text, cols - 2).map((r) => row("  " + r, cols));

/** The single link `rows` get when only `real` exists, as [path, start, end]. */
function onlyLink(rows, cols, real) {
  const cands = findPathCandidates(rows, rows.map(() => false), cols);
  const links = pickLinks(cands, cols, files(real));
  assert.equal(links.length, 1, JSON.stringify(pathsOf(cands)));
  return [links[0].path, links[0].candidate.start, links[0].candidate.end];
}

check("a path with spaces on one row is linked whole", () => {
  const cols = 145;
  const rows = [row("  Should I commit the report to docs/ so it isn't lost?", cols), row("", cols), row("  Report: " + spaced, cols)];
  assert.deepEqual(onlyLink(rows, cols, spaced), [spaced, { x: 10, row: 2 }, { x: 10 + spaced.length - 1, row: 2 }]);
});

check("…and when the TUI wrapped it at one of its spaces", () => {
  const cols = 127; // the session's width now
  const rows = claudeReply("Report: " + spaced, cols);
  assert.equal(rows.length, 2, "wrapped at a space");
  const [path, start, end] = onlyLink(rows, cols, spaced);
  assert.equal(path, spaced);
  assert.deepEqual(start, { x: 10, row: 0 });
  assert.deepEqual(end, { x: 2 + "dialects.md".length - 1, row: 1 });
});

check("…and on a phone, cut mid-word at the edge and wrapped at spaces", () => {
  const cols = 42;
  const rows = claudeReply("Report: " + spaced + " is ready.", cols);
  assert.ok(rows.length >= 4, rows.map((r) => r.join("")).join("\n"));
  const [path, start] = onlyLink(rows, cols, spaced);
  assert.equal(path, spaced);
  assert.deepEqual(start, { x: 10, row: 0 });
});

check("a quoted path with spaces is found, with or without a slash", () => {
  const cols = 120;
  const cmd = findPathCandidates(
    [row(`  ⎿  $ sed -n 1,8p "reports/TTS landscape and Chinese dialects.md"; echo ...`, cols)],
    [false],
    cols,
  );
  assert.ok(pathsOf(cmd).some((p) => p[0] === "reports/TTS landscape and Chinese dialects.md"));
  // GNU ls quotes a name with a space in it.
  const ls = findPathCandidates([row("'TTS landscape.md'  plain.md  'a b c.png'", cols)], [false], cols);
  const names = pathsOf(ls).map((p) => p[0]);
  assert.ok(names.includes("TTS landscape.md") && names.includes("a b c.png"), JSON.stringify(names));
});

check("prose around a path with spaces stays out of it", () => {
  const cols = 100;
  const rows = [row("I wrote it. reports/a b.md and /tmp/c d.md are both there; see TTS landscape.md too", cols)];
  const cands = findPathCandidates(rows, [false], cols);
  const spacedOnes = pathsOf(cands).map((p) => p[0]).filter((p) => p.includes(" "));
  // A bare name with spaces could start at any word, so it isn't offered.
  assert.ok(!spacedOnes.some((p) => p.includes("landscape")), JSON.stringify(spacedOnes));
  // Not across a full stop, nor into a path that starts afresh.
  assert.ok(!spacedOnes.some((p) => p.includes("it.") || p.includes("and /tmp")), JSON.stringify(spacedOnes));
  const links = pickLinks(cands, cols, files("reports/a b.md", "/tmp/c d.md"));
  assert.deepEqual(links.map((l) => l.path).sort(), ["/tmp/c d.md", "reports/a b.md"]);
});

// ── CJK text run into a path: what Claude Code printed in session c07f04a7 ──

const artDir = "/tmp/claude-1000/s/363932833869/scratchpad/art/";
const CJK = /[\u3001-\u30ff\u4e00-\u9fff\uac00-\ud7a3\uff01-\uff60]/u;
/** `row`, with every CJK character two cells wide. */
const cjkRow = (text, cols) => row(text, cols, new Set(Array.from(text).filter((c) => CJK.test(c))));
/** The links one row gets when only `real` exist, as the paths they open. */
const cjkLinks = (text, ...real) =>
  pickLinks(findPathCandidates([cjkRow(text, 160)], [false], 160), 160, files(...real)).map((l) => l.path);

check("a path right after a full-width colon is linked, without its label", () => {
  const cols = 127;
  const rows = [
    cjkRow(`  - 普通比例 9:16：${artDir}office-O1.png`, cols),
    cjkRow(`  - 窄长手机比例：${artDir}office-O2.png`, cols),
  ];
  const links = pickLinks(
    findPathCandidates(rows, [false, false], cols),
    cols,
    files(artDir + "office-O1.png", artDir + "office-O2.png"),
  );
  const len = (artDir + "office-O1.png").length;
  assert.deepEqual(
    links.map((l) => [l.path, l.candidate.start, l.candidate.end]).sort(),
    [
      // Column 20 (1-based) is where the session's recording draws it.
      [artDir + "office-O1.png", { x: 19, row: 0 }, { x: 19 + len - 1, row: 0 }],
      [artDir + "office-O2.png", { x: 18, row: 1 }, { x: 18 + len - 1, row: 1 }],
    ],
  );
});

check("…and on a phone, where the TUI cuts it at the edge", () => {
  const cols = 42;
  const path = artDir + "office-O2.png";
  const room = cols - 18; // after "  - 窄长手机比例："
  const rows = [
    cjkRow(`  - 窄长手机比例：${path.slice(0, room)}`, cols),
    row("    " + path.slice(room, room + cols - 4), cols),
  ];
  assert.ok(path.length <= room + cols - 4);
  assert.deepEqual(onlyLink(rows, cols, path), [
    path,
    { x: 18, row: 0 },
    { x: 4 + path.length - room - 1, row: 1 },
  ]);
});

check("a path inside a sentence with no spaces is linked", () => {
  assert.deepEqual(cjkLinks("图片在/tmp/a.png里。", "/tmp/a.png"), ["/tmp/a.png"]);
  assert.deepEqual(cjkLinks("见“docs/r.md”。", "docs/r.md"), ["docs/r.md"]);
  assert.deepEqual(cjkLinks("路径:/tmp/a.png", "/tmp/a.png"), ["/tmp/a.png"]);
  assert.deepEqual(cjkLinks("改了src/a.rs:42，还有报告.md。", "src/a.rs", "报告.md").sort(), ["src/a.rs"]);
  assert.deepEqual(cjkLinks("改了src/a.rs:42，报告.md。", "src/a.rs", "报告.md").sort(), ["src/a.rs", "报告.md"]);
  assert.deepEqual(cjkLinks("ファイルは/tmp/a.pngです", "/tmp/a.png"), ["/tmp/a.png"]);
  assert.deepEqual(cjkLinks("파일/tmp/a.png를", "/tmp/a.png"), ["/tmp/a.png"]);
});

check("a file name that holds such text is still linked whole", () => {
  const p = "/home/u/文档/标题：副标题（终稿）.md";
  assert.deepEqual(cjkLinks(p, p, "/home/u", "副标题"), [p]);
  assert.deepEqual(cjkLinks(`报告：${p}。`, p), [p]);
});

check("a path with spaces is linked with such text around it", () => {
  assert.deepEqual(cjkLinks("报告：/tmp/my shots/a b.png，请看", "/tmp/my shots/a b.png"), ["/tmp/my shots/a b.png"]);
});

check("a URL's CJK parts are not taken for paths", () => {
  const cands = findPathCandidates([cjkRow("见https://example.com/文档/a.png", 60)], [false], 60);
  assert.deepEqual(pathsOf(cands), []);
});

check("a dense CJK row asks for few enough paths to fit one request", () => {
  const text = "在Node.js里用React写src/App.tsx，再改README.md和docs/a.md；最后跑npm test，看/tmp/out/b.png。";
  const cands = findPathCandidates([cjkRow(text, 160)], [false], 160);
  const asked = [...new Set(cands.flatMap((c) => c.paths))];
  assert.ok(asked.length <= 64, `${asked.length} paths`);
  for (const p of ["src/App.tsx", "README.md", "docs/a.md", "/tmp/out/b.png"]) assert.ok(asked.includes(p), p);
});

// ── link labels drawn without their path (Codex, session 66209ac8) ────────

/** A row and its underline mask: `[[text, underlined?], …]` pieces. */
function styledRow(pieces, cols) {
  const text = pieces.map(([t]) => t).join("");
  const under = pieces.flatMap(([t, u]) => Array.from(t, () => !!u));
  while (under.length < cols) under.push(false);
  return [row(text, cols), under];
}
const runsOf = (styled) => findUnderlinedRuns(styled.map((s) => s[0]), styled.map((s) => s[1]));

check("an underlined label is one run, spaces and all", () => {
  const cols = 127;
  const runs = runsOf([
    styledRow([["• Use Image to 3D with "], ["Momo’s front reference", true], [". If you use multiview, add "], ["the back reference", true], [" in the rear slot."]], cols),
  ]);
  assert.deepEqual(runs.map((r) => r.text), ["Momo’s front reference", "the back reference"]);
  assert.deepEqual([runs[0].start, runs[0].end], [{ x: 23, row: 0 }, { x: 23 + "Momo’s front reference".length - 1, row: 0 }]);
});

check("a label wrapped onto the next row is offered joined", () => {
  const cols = 60;
  const runs = runsOf([
    styledRow([["  textures for one "], ["H3.5 generation with detailed", true]], cols),
    styledRow([["  "], ["geometry", true], [" (see the docs)."]], cols),
  ]);
  const texts = runs.map((r) => r.text);
  assert.ok(texts.includes("H3.5 generation with detailed geometry"), JSON.stringify(texts));
  const joined = runs.find((r) => r.text.endsWith("geometry") && r.text.startsWith("H3.5"));
  assert.deepEqual([joined.start, joined.end], [{ x: 19, row: 0 }, { x: 9, row: 1 }]);
});

check("…but two labels a row each stay findable on their own", () => {
  const cols = 30;
  const runs = runsOf([styledRow([["  "], ["front view", true]], cols), styledRow([["  "], ["back view", true]], cols)]);
  const texts = runs.map((r) => r.text);
  for (const t of ["front view", "back view", "front view back view"]) assert.ok(texts.includes(t), JSON.stringify(texts));
});

check("plain text and runs split by more than a space are not joined", () => {
  const cols = 40;
  const runs = runsOf([styledRow([["see "], ["a.png", true], ["  "], ["b.png", true], [" and c.png"]], cols)]);
  assert.deepEqual(runs.map((r) => r.text), ["a.png", "b.png"]);
});

// ── files a TUI links with OSC 8 (agy, session 3dc154c5) ─────────────────────

/** A row's cells and their hyperlink targets, from `[text, href?]` parts. */
function linkedRow(parts, cols) {
  const hrefs = parts.flatMap(([text, href]) => Array.from(text, () => href));
  while (hrefs.length < cols) hrefs.push(undefined);
  return { cells: row(parts.map(([t]) => t).join(""), cols), hrefs };
}

const SLEEVE = "/w/work/gemini-tripo-turnarounds/05_outer_sleeve_left_turnaround.jpg";
const sleeveRows = [
  linkedRow([["  Sleeve │ "], ["work/gemini-tripo-turnarounds/05_ou", `file://${SLEEVE}`], [" │ left"]], 60),
  linkedRow([["         │ "], ["ter_sleeve_left_turnaround.jpg", `file://${SLEEVE}`], ["      │ only"]], 60),
];

check("a path cut up in a table cell is linked by its hyperlink, on each row", () => {
  const printed = findPathCandidates(sleeveRows.map((r) => r.cells), [false, false], 60);
  assert.equal(pickLinks(printed, 60, files(SLEEVE)).length, 0, "the text alone names no file");
  const links = sleeveRows.flatMap((r, i) => pickLinks(findFileHyperlinks(r.hrefs, i), 60, files(SLEEVE)));
  assert.deepEqual(
    links.map((l) => [l.path, l.candidate.start, l.candidate.end]),
    [
      [SLEEVE, { x: 11, row: 0 }, { x: 45, row: 0 }],
      [SLEEVE, { x: 11, row: 1 }, { x: 40, row: 1 }],
    ],
  );
});

check("two hyperlinks side by side stay two links", () => {
  const { hrefs } = linkedRow([["a", "file:///w/a.png"], ["b", "file:///w/b.png"]], 10);
  assert.deepEqual(
    findFileHyperlinks(hrefs, 0).map((c) => [c.paths[0], c.start.x, c.end.x]),
    [["/w/a.png", 0, 0], ["/w/b.png", 1, 1]],
  );
});

check("a hyperlink's escapes and line numbers are read off its target", () => {
  const paths = (href) => findFileHyperlinks(linkedRow([["x", href]], 4).hrefs, 0).map((c) => c.paths);
  assert.deepEqual(paths("file:///w/my%20report%231.md"), [["/w/my report#1.md"]]);
  assert.deepEqual(paths("file:///w/app.py#L12"), [["/w/app.py#L12", "/w/app.py"]]);
  assert.deepEqual(paths("file:///w/app.py#L12-L20"), [["/w/app.py#L12-L20", "/w/app.py"]]);
  assert.deepEqual(paths("file:///w/app.py#L12-20"), [["/w/app.py#L12-20", "/w/app.py"]]);
});

// Claude Code 2.1.358 links a Markdown label to the target as the reply wrote it.
check("a hyperlink to a path as written names that path", () => {
  const paths = (href) => findFileHyperlinks(linkedRow([["x", href]], 4).hrefs, 0).flatMap((c) => c.paths);
  assert.deepEqual(paths("notes/page.html"), ["notes/page.html"]);
  assert.deepEqual(paths("/w/notes/page.html"), ["/w/notes/page.html"]);
  assert.deepEqual(paths("app.py:12"), ["app.py"]);
  assert.deepEqual(paths("src/app.py#L12"), ["src/app.py#L12", "src/app.py"]);
  assert.deepEqual(paths("my%20notes/a.md"), ["my%20notes/a.md", "my notes/a.md"]);
  assert.deepEqual(paths("README.md#set-up"), ["README.md"]);
  assert.deepEqual(paths("docs/100%.md"), ["docs/100%.md"]);
  assert.deepEqual(paths("C:\\w\\a.md"), ["C:\\w\\a.md"]);
  assert.deepEqual(paths("#set-up"), []);
});

// Codex 0.180 names its host in a file's hyperlink.
check("a hyperlink to a file on a named host is asked about as it stands", () => {
  const paths = (href) => findFileHyperlinks(linkedRow([["x", href]], 4).hrefs, 0).flatMap((c) => c.paths);
  assert.deepEqual(paths("file://debian/w/my%20report.md"), ["file://debian/w/my%20report.md"]);
  assert.deepEqual(paths("file://debian/w/app.py#L12"), ["file://debian/w/app.py#L12", "file://debian/w/app.py"]);
  assert.deepEqual(paths("file://LOCALHOST/w/a.png"), ["/w/a.png"]);
});

check("only files are taken from hyperlinks", () => {
  for (const href of ["https://x.com/a.png", "javascript:alert(1)", "file://debian/", "file://debian", "mailto:a@b.c", "data:text/plain,a.png"]) {
    assert.deepEqual(findFileHyperlinks(linkedRow([["a.png", href]], 10).hrefs, 0), [], href);
  }
});

check("a hyperlink's target wins over a longer path its text is part of", () => {
  const { cells, hrefs } = linkedRow([["see docs/"], ["a.md", "file:///w/other/a.md"]], 30);
  const printed = findPathCandidates([cells], [false], 30);
  const links = pickLinks([...printed, ...findFileHyperlinks(hrefs, 0)], 30, files("docs/a.md", "/w/other/a.md"));
  assert.deepEqual(links.map((l) => l.path), ["/w/other/a.md"]);
  // …but a target that names nothing takes nothing away.
  const dead = pickLinks([...printed, ...findFileHyperlinks(hrefs, 0)], 30, files("docs/a.md"));
  assert.deepEqual(dead.map((l) => l.path), ["docs/a.md"]);
});

if (failures) {
  console.log(`\n${failures} failure(s)`);
  process.exit(1);
}
console.log("\nterminalPaths: all ok");

// Headless-Chrome proof that a click on a file in a Claude Code session opens
// ASM's preview, never Claude's own (session ab5bed9f). Since 2.1.335 Claude
// opens the file itself, in a panel beside the chat, when a click on a path
// reaches it in a git repository and a window of 110 columns or more. No setting
// turns off that panel alone, so no such click may get through. Three did:
//
//   1. A Markdown link to a file. Claude draws it as an OSC 8 hyperlink whose
//      target is the text as written, `notes/page.html`, not a `file://` URL.
//   2. A click while the daemon was being asked about the text under it. Claude
//      underlines a path when the pointer moves onto it; that redraw makes xterm
//      drop the link and ask for it again.
//   3. A click so soon after the pointer arrived (any tap on a phone) that
//      nothing had been asked yet.
//
// A click on anything else must still reach Claude, also when the daemon first
// had to be asked, and so must a drag, which selects text there.
//
// Claude is a stand-in: a script named `claude` first on the daemon's PATH. It
// draws the bytes that 2.1.358 draws and opens its "panel" as that does, when
// the button is released on a path.
//
//   cargo build -p asm-daemon && (cd client && npm run build)
//   node scripts/claude-file-link-test.mjs     # sandboxed: daemon + chrome

import fs from "node:fs";
import { join } from "node:path";
import { createSandbox, checker, escapePreview, sleep, TINY_PNG } from "./lib/testenv.mjs";

const { check, report } = checker();
const sb = await createSandbox("asm-claude-links");

const FAKE_CLAUDE = `#!/usr/bin/env node
// Stand-in Claude Code for claude-file-link-test.mjs.
const fs = require("fs");
const cwd = process.cwd();
const link = (href, label) => "\\x1b]8;id=1bjwrd2;" + href + "\\x07\\x1b[94m" + label + "\\x1b]8;;\\x07\\x1b[m";
let hot = "";
let log = [];
let spots = [];
function draw() {
  const cols = process.stdout.columns || 80;
  spots = [];
  let s = "\\x1b[?25l";
  // Text at a row and column that Claude takes for a path: underlined while the
  // pointer is on it, and written with a hyperlink reset before and after.
  const path = (row, col, text, name = text) => {
    spots.push({ row, from: col, to: col + text.length - 1, name });
    s += "\\x1b[" + row + ";" + col + "H\\x1b]8;;\\x07" + (hot === name ? "\\x1b[4m" : "") + text + "\\x1b]8;;\\x07\\x1b[m";
  };
  const label = (row, href, text) => {
    spots.push({ row, from: 7, to: 6 + text.length, name: href });
    s += "\\x1b[" + row + ";1H  And " + link(href, text) + " too.";
  };
  s += "\\x1b[1;1H\\u25cf The report is at";
  path(1, 20, "notes/hello.png");
  label(3, "notes/page.png", "the page");
  label(4, "notes/my%20page.png#top", "spaced page");
  label(5, "code.txt:2", "line two");
  // A long absolute path, cut at the last column and continued after an indent.
  const base = cwd + "/long/";
  const full = base + "x".repeat(Math.max(4, cols - 4 - base.length + 6)) + "/wrapped.png";
  fs.mkdirSync(require("path").dirname(full), { recursive: true });
  fs.copyFileSync(cwd + "/notes/hello.png", full);
  s += "\\x1b[7;1H  -";
  path(7, 5, full.slice(0, cols - 4), full);
  path(8, 5, full.slice(cols - 4), full);
  path(10, 3, "notes/slow.png");
  path(11, 3, "notes/stale.png");
  path(12, 3, "notes/gone-a.png");
  path(13, 3, "notes/gone-b.png");
  path(14, 3, "notes/gone-c.png");
  path(15, 3, "notes/tap.png");
  s += "\\x1b[16;1HCLAUDE-READY " + cols + "\\x1b[17;1H\\x1b[KLOG[" + log.join(" ") + "]";
  process.stdout.write(s);
}
process.stdout.write("\\x1b[?1049h\\x1b[?1000h\\x1b[?1002h\\x1b[?1003h\\x1b[?1006h\\x1b[2J");
draw();
process.stdout.on("resize", () => { process.stdout.write("\\x1b[2J"); draw(); });
process.stdin.setRawMode(true);
process.stdin.on("data", (d) => {
  for (const [, b, x, y, end] of d.toString("latin1").matchAll(/\\x1b\\[<(\\d+);(\\d+);(\\d+)([Mm])/g)) {
    const at = spots.find((p) => p.row === +y && p.from <= +x && +x <= p.to)?.name ?? "";
    if (b === "35") { if (at === hot) continue; hot = at; }
    else if (b === "0") log.push(end === "M" ? "down" : at ? "PANEL" : "up");
    else if (b === "32") { if (log.at(-1) !== "drag") log.push("drag"); }
    draw();
  }
  // Any key clears the log.
  if (d.includes("c")) { log = []; draw(); }
});
process.stdin.resume();
`;

async function main() {
  const home = join(sb.tmp, "home");
  const fakeBin = join(sb.tmp, "bin");
  fs.mkdirSync(home, { recursive: true });
  fs.mkdirSync(fakeBin, { recursive: true });
  fs.writeFileSync(join(fakeBin, "claude"), FAKE_CLAUDE, { mode: 0o755 });
  fs.mkdirSync(join(sb.cwd, "notes"), { recursive: true });
  for (const name of ["hello", "page", "my page", "slow", "stale", "tap"]) {
    fs.writeFileSync(join(sb.cwd, "notes", `${name}.png`), TINY_PNG);
  }
  fs.writeFileSync(join(sb.cwd, "code.txt"), "one\ntwo\n");

  await sb.startAppDaemon("daemon", { HOME: home, PATH: `${fakeBin}:${process.env.PATH}` });
  const { session } = await sb.api("/api/sessions", {
    method: "POST",
    body: JSON.stringify({ agent_plugin_id: "claude", cwd: sb.cwd }),
  });
  check("claude session created", session.status === "running", session.id.slice(0, 8));

  const chrome = await sb.startChrome();
  const page = await chrome.openPage("about:blank");
  const { S, evalJs, waitFor } = page;
  await S("Page.addScriptToEvaluateOnNewDocument", {
    source: `window.__sent = [];
      const send = WebSocket.prototype.send;
      WebSocket.prototype.send = function (d) {
        if (typeof d === "string") window.__sent.push(d);
        return send.call(this, d);
      };
      // A daemon that takes its time over what the text under the pointer is.
      window.__askDelay = 0;
      const realFetch = window.fetch;
      window.fetch = async (input, init) => {
        const url = typeof input === "string" ? input : input.url;
        if (window.__askDelay && /\\/files\\/(stat|links)/.test(url)) await new Promise((r) => setTimeout(r, window.__askDelay));
        return realFetch(input, init);
      };
      // Moves the clock on, for what is remembered only so long.
      window.__skew = 0;
      const now = Date.now.bind(Date);
      Date.now = () => now() + window.__skew;`,
  });
  await S("Page.navigate", { url: `${sb.http}/` });
  check("session row rendered", await waitFor("!!document.querySelector('.session-row')"));
  await evalJs("document.querySelector('.session-row').click()");
  check("terminal attached", await waitFor(`window.__sent.some((f) => JSON.parse(f).t === "r")`));
  const grid = JSON.parse(
    await evalJs(`JSON.stringify(window.__sent.map((f) => JSON.parse(f)).filter((f) => f.t === "r").at(-1))`),
  );
  check(
    "claude's screen drawn at the terminal's width",
    await waitFor(`document.querySelector('.terminal-host .xterm-rows')?.textContent.includes('CLAUDE-READY ${grid.cols}')`),
    `${grid.cols}x${grid.rows}`,
  );

  // ── page helpers ──────────────────────────────────────────────────────────
  const cellOf = async (needle, offset = 0) => {
    const at = JSON.parse(
      await evalJs(`(() => {
        const rows = [...document.querySelectorAll('.terminal-host .xterm-rows > div')];
        const r = document.querySelector('.terminal-host .xterm-screen').getBoundingClientRect();
        for (let i = 0; i < rows.length; i++) {
          const x = rows[i].textContent.replaceAll('\\u00a0', ' ').indexOf(${JSON.stringify(needle)});
          if (x >= 0) return JSON.stringify({ row: i, col: x, left: r.left, top: r.top, w: r.width, h: r.height });
        }
        return "null";
      })()`),
    );
    if (!at) throw new Error(`not on screen: ${needle}`);
    return {
      x: at.left + (at.col + offset + 0.5) * (at.w / grid.cols),
      y: at.top + (at.row + 0.5) * (at.h / grid.rows),
    };
  };
  const mouse = (type, p, extra = {}) =>
    S("Input.dispatchMouseEvent", { type, x: p.x, y: p.y, button: "none", ...extra });
  const down = (p) => mouse("mousePressed", p, { button: "left", buttons: 1, clickCount: 1 });
  const up = (p) => mouse("mouseReleased", p, { button: "left", buttons: 0, clickCount: 1 });
  const title = () => evalJs("document.querySelector('.terminal-host .xterm')?.getAttribute('title') ?? ''");
  const titled = (name) =>
    waitFor(`(document.querySelector('.terminal-host .xterm')?.title ?? '').includes(${JSON.stringify(name)})`, 3000);
  const previewed = () => waitFor("document.querySelector('.image-modal img')?.naturalWidth === 1", 3000);
  /** What reached Claude since the last call. */
  const reached = async () => {
    await sleep(150); // time for a report to go there and be drawn
    const log = await evalJs("document.querySelector('.terminal-host .xterm-rows').textContent.match(/LOG\\[([^\\]]*)\\]/)?.[1] ?? '?'");
    if (log) {
      await evalJs("document.querySelector('.terminal-host .xterm-helper-textarea').focus()");
      await S("Input.dispatchKeyEvent", { type: "char", text: "c" });
      await waitFor("document.querySelector('.terminal-host .xterm-rows').textContent.includes('LOG[]')", 3000);
    }
    return log;
  };
  const away = async () => mouse("mouseMoved", await cellOf("CLAUDE-READY", 2));
  const setDelay = (ms) => evalJs(`window.__askDelay = ${ms}`);
  /** The preview opened and Claude saw nothing of the click. */
  const opensOurs = async (what) => {
    const shown = await previewed();
    if (shown) await escapePreview(page);
    const log = await reached();
    check(`${what}: opens ASM's preview`, shown);
    check(`${what}: Claude never sees the click`, log === "", log);
    await away();
  };

  // ── 1: what Claude links ──────────────────────────────────────────────────
  for (const [what, needle, name] of [
    ["a printed path", "notes/hello.png", "hello.png"],
    ["a Markdown link's label", "the page", "page.png"],
    ["a label whose target is escaped and has an anchor", "spaced page", "my page.png"],
    ["a path cut over two rows", "wrapped.png", "wrapped.png"],
  ]) {
    const p = await cellOf(needle, 4);
    await mouse("mouseMoved", p);
    check(`${what}: is a link`, await titled(name), await title());
    await down(p);
    await up(p);
    await opensOurs(what);
  }
  {
    await mouse("mouseMoved", await cellOf("line two", 2));
    check("a label whose target names a line: is a link", await titled("code.txt"), await title());
    await away();
  }

  // ── 2: a click while the daemon is asked again ────────────────────────────
  {
    // Long enough after the last answers that they are asked for again.
    await evalJs("window.__skew += 60000");
    const p = await cellOf("notes/stale.png", 4);
    await mouse("mouseMoved", p);
    check("a path claude underlines: is a link", await titled("stale.png"), await title());
    await away();
    await evalJs("window.__skew += 60000");
    await setDelay(400);
    await mouse("mouseMoved", p);
    await sleep(150); // Claude has underlined it; the daemon hasn't answered
    await down(p);
    await up(p);
    await opensOurs("a click while a known path is asked about again");
  }
  // ── 3: a click before anything was asked ──────────────────────────────────
  {
    const p = await cellOf("notes/slow.png", 4);
    await mouse("mouseMoved", p);
    await down(p);
    await up(p);
    await opensOurs("a click as soon as the pointer is there");
  }

  {
    await S("Emulation.setTouchEmulationEnabled", { enabled: true });
    const p = await cellOf("notes/tap.png", 4);
    await S("Input.dispatchTouchEvent", { type: "touchStart", touchPoints: [p] });
    await S("Input.dispatchTouchEvent", { type: "touchEnd", touchPoints: [] });
    await opensOurs("a tap");
    await S("Emulation.setTouchEmulationEnabled", { enabled: false });
  }

  // ── what must still reach Claude ──────────────────────────────────────────
  {
    const p = await cellOf("notes/gone-a.png", 4);
    await mouse("mouseMoved", p);
    await down(p);
    await up(p);
    await sleep(700);
    const log = await reached();
    check("a click on a path that names nothing: reaches Claude once the daemon has said so", log === "down PANEL", log);
    await away();
  }
  {
    const p = await cellOf("notes/gone-b.png", 4);
    await mouse("mouseMoved", p);
    await down(p);
    await sleep(700); // answered while the button is still down
    await up(p);
    const log = await reached();
    check("a slow click on one: reaches Claude whole", log === "down PANEL", log);
    await away();
  }
  {
    const p = await cellOf("notes/gone-c.png", 4);
    const q = await cellOf("CLAUDE-READY", 6);
    await mouse("mouseMoved", p);
    await down(p);
    await mouse("mouseMoved", { x: p.x + 40, y: p.y }, { button: "left", buttons: 1 });
    await mouse("mouseMoved", q, { button: "left", buttons: 1 });
    await up(q);
    const log = await reached();
    check("a drag from text not asked about yet: reaches Claude without waiting", log === "down drag up", log);
  }
  await setDelay(0);
  {
    const p = await cellOf("CLAUDE-READY", 3);
    await mouse("mouseMoved", p);
    await down(p);
    await up(p);
    const log = await reached();
    check("a click on plain text: reaches Claude", log === "down up", log);
  }

  await chrome.send("Target.closeTarget", { targetId: page.targetId }).catch(() => {});
  chrome.ws.close();
  return report("a click on a file in a Claude session opens ASM's preview, not Claude's");
}

main()
  .then((pass) => {
    sb.cleanup();
    process.exit(pass ? 0 : 1);
  })
  .catch((e) => {
    console.error(e);
    sb.cleanup();
    process.exit(1);
  });

// Headless-Chrome proof of host-file links in a Codex session (session
// 66209ac8): what Codex draws must download the file it names.
//
//   1. A Markdown link to a local file, `[Momo’s front reference](refs/…png)`,
//      which Codex draws as its underlined label alone: the path is never on
//      screen. The daemon reads the label → path pairs from the rollout
//      (GET …/files/links, plugins/file_links.rs) and the client links
//      underlined text that matches a label (terminalLinks.ts).
//   2. A long path Codex broke after a hyphen, one column short of the edge,
//      continued on the next row (terminalPaths.ts `cutInto`).
//   3. A Markdown link to a web page, which Codex draws as an OSC 8 hyperlink
//      (session 47c5c547). Codex redraws a link when the pointer moves onto
//      it, presses it and lets go, and each redraw made xterm drop the link it
//      was tracking, so the click was lost. The client now owns the
//      click (terminalLinks.ts): it must open the page in a new tab, and the
//      press must not reach Codex.
//
// Codex is a stand-in: a script named `codex` first on the daemon's PATH that
// writes its rollout under a private HOME, as Codex does, and draws like it,
// holding mouse reporting (any motion, as Codex does) in the alternate screen.
//
//   cargo build -p asm-daemon && (cd client && npm run build)
//   node scripts/codex-file-link-test.mjs     # sandboxed: daemon + chrome

import fs from "node:fs";
import { join } from "node:path";
import { createSandbox, checker, escapePreview, savePreview, sleep, TINY_PNG } from "./lib/testenv.mjs";

const { check, report } = checker();
const sb = await createSandbox("asm-codex-links");

const LABEL = "Momo’s front reference";
const BACK_BYTES = "the back view\n";
// The web link's label (wide characters, as in 47c5c547) and its page: one the
// sandbox daemon serves, so the new tab has somewhere real to go.
const WEB_LABEL = "查看三列对照图";
const WEB_URL = `${sb.http}/health?from=codex-link`;

const FAKE_CODEX = `#!/usr/bin/env node
// Stand-in Codex for codex-file-link-test.mjs.
const fs = require("fs");
const path = require("path");
const crypto = require("crypto");
const cwd = process.cwd();
const id = crypto.randomUUID();
const dir = path.join(process.env.HOME, ".codex", "sessions", "2026", "12", "14");
fs.mkdirSync(dir, { recursive: true });
const reply = ${JSON.stringify(
  `Use Image to 3D with [${LABEL}](refs/momo-front.png). Ask for a key at [Tripo API account](https://developers.tripo3d.ai/).`,
)};
fs.writeFileSync(
  path.join(dir, "rollout-2026-12-14T00-00-00-" + id + ".jsonl"),
  [
    JSON.stringify({ type: "session_meta", payload: { id, cwd } }),
    JSON.stringify({ type: "response_item", payload: { type: "message", role: "assistant",
      content: [{ type: "output_text", text: reply }] } }),
  ].join("\\n") + "\\n",
);
const ul = (t) => "\\x1b[4m\\x1b[38;5;111m" + t + "\\x1b[24m\\x1b[39m";
// Row 7 holds the web link, drawn as Codex draws one: an OSC 8 hyperlink with
// each wide character placed by its own cursor move. \`hot\` is the colour
// Codex switches to while the pointer is on it.
function webLink(hot) {
  let s = "\\x1b[7;1H\\u2022 \\x1b[4m" + (hot ? "" : "\\x1b[38;5;111;49m") +
    "\\x1b]8;;" + ${JSON.stringify(WEB_URL)} + "\\x07";
  let col = 3;
  for (const ch of ${JSON.stringify(WEB_LABEL)}) {
    s += "\\x1b[7;" + col + "H" + ch;
    col += 2;
  }
  return s + "\\x1b]8;;\\x07\\x1b[24m\\x1b[39;49m";
}
let hot = false;
let presses = 0;
function draw() {
  const cols = process.stdout.columns || 80;
  // "  " + head ends one column short of the edge, as Codex leaves it.
  const base = path.join(cwd, "w");
  const head = base + "x".repeat(Math.max(1, cols - 3 - base.length - "/momo-".length)) + "/momo-";
  fs.mkdirSync(path.dirname(head), { recursive: true });
  fs.writeFileSync(head + "back.png", ${JSON.stringify(BACK_BYTES)});
  process.stdout.write(
    "\\x1b[?1049h\\x1b[?1000h\\x1b[?1003h\\x1b[?1006h\\x1b[2J\\x1b[H" +
      "\\u2022 Use Image to 3D with " + ul(${JSON.stringify(LABEL)}) + ".\\r\\n\\r\\n" +
      "\\u2022 Back reference\\r\\n" +
      "  " + head + "\\r\\n" +
      "  back.png\\r\\n\\r\\n" +
      webLink(hot) +
      "\\x1b[9;1HCODEX-READY " + cols + "\\r\\n",
  );
}
draw();
process.stdout.on("resize", draw);
// Raw, as Codex holds the tty: mouse reports carry no newline.
process.stdin.setRawMode(true);
process.stdin.on("data", (d) => {
  const reports = d.toString("latin1").match(/\\x1b\\[<\\d+;\\d+;\\d+[Mm]/g) ?? [];
  if (reports.length === 0) return;
  // Every report redraws the link, as Codex's hover and press styles do.
  hot = !hot;
  for (const r of reports) if (/^\\x1b\\[<0;/.test(r) && r.endsWith("M")) presses++;
  process.stdout.write(webLink(hot) + (presses ? "\\x1b[11;1HPRESSES " + presses : "") + "\\x1b[10;1H");
});
process.stdin.resume();
`;

async function main() {
  const home = join(sb.tmp, "home");
  const fakeBin = join(sb.tmp, "bin");
  fs.mkdirSync(home, { recursive: true });
  fs.mkdirSync(fakeBin, { recursive: true });
  fs.writeFileSync(join(fakeBin, "codex"), FAKE_CODEX, { mode: 0o755 });
  fs.mkdirSync(join(sb.cwd, "refs"), { recursive: true });
  fs.writeFileSync(join(sb.cwd, "refs", "momo-front.png"), TINY_PNG);

  await sb.startAppDaemon("daemon", { HOME: home, PATH: `${fakeBin}:${process.env.PATH}` });
  const { session } = await sb.api("/api/sessions", {
    method: "POST",
    body: JSON.stringify({ agent_plugin_id: "codex", cwd: sb.cwd }),
  });
  check("codex session created", session.status === "running", session.id.slice(0, 8));

  // The route: the rollout's file links, without the web one.
  let links = [];
  for (let i = 0; i < 50 && links.length === 0; i++) {
    links = (await sb.api(`/api/sessions/${session.id}/files/links`)).links;
    if (links.length === 0) await sleep(200);
  }
  check(
    "files/links lists the label and its path, not the web link",
    JSON.stringify(links) === JSON.stringify([{ label: LABEL, target: "refs/momo-front.png" }]),
    JSON.stringify(links),
  );

  const chrome = await sb.startChrome();
  const events = [];
  const dialogs = [];
  chrome.ws.addEventListener("message", (ev) => {
    const m = JSON.parse(ev.data);
    if (m.method) events.push(m);
    // A dialog would block every later evaluate: dismiss it, and fail on it
    // below. (xterm's own OSC 8 click asks with confirm() before it opens.)
    if (m.method === "Page.javascriptDialogOpening") {
      dialogs.push(m.params.message);
      chrome.send("Page.handleJavaScriptDialog", { accept: false }, m.sessionId).catch(() => {});
    }
  });
  const downloadDir = join(sb.tmp, "downloads");
  fs.mkdirSync(downloadDir);
  await chrome.send("Browser.setDownloadBehavior", {
    behavior: "allowAndName",
    downloadPath: downloadDir,
    eventsEnabled: true,
  });

  const page = await chrome.openPage("about:blank");
  const { S, evalJs, waitFor } = page;
  await S("Network.enable");
  await S("Network.setCacheDisabled", { cacheDisabled: true });
  await S("Page.addScriptToEvaluateOnNewDocument", {
    source: `window.__sent = [];
      const send = WebSocket.prototype.send;
      WebSocket.prototype.send = function (d) {
        if (typeof d === "string") window.__sent.push(d);
        return send.call(this, d);
      };`,
  });
  await S("Page.navigate", { url: `${sb.http}/` });
  check("session row rendered", await waitFor("!!document.querySelector('.session-row')"));
  await evalJs("document.querySelector('.session-row').click()");
  check("terminal attached", await waitFor(`window.__sent.some((f) => JSON.parse(f).t === "r")`));
  const grid = JSON.parse(
    await evalJs(
      `JSON.stringify(window.__sent.map((f) => JSON.parse(f)).filter((f) => f.t === "r").at(-1))`,
    ),
  );
  // Drawn at the grid's width (the stand-in redraws on every resize).
  check(
    "codex screen drawn at the terminal's width",
    await waitFor(`document.querySelector('.terminal-host .xterm-rows')?.textContent.includes('CODEX-READY ${grid.cols}')`),
    `${grid.cols}x${grid.rows}`,
  );

  // ── page helpers (as in host-file-link-test.mjs) ─────────────────────────
  const screenRect = async () =>
    JSON.parse(
      await evalJs(
        `JSON.stringify(document.querySelector('.terminal-host .xterm-screen').getBoundingClientRect())`,
      ),
    );
  const cellOf = async (needle, offset = 0) => {
    const at = JSON.parse(
      await evalJs(`(() => {
        const rows = [...document.querySelectorAll('.terminal-host .xterm-rows > div')];
        for (let i = 0; i < rows.length; i++) {
          const x = rows[i].textContent.indexOf(${JSON.stringify(needle)});
          if (x >= 0) return JSON.stringify({ row: i, col: x });
        }
        return "null";
      })()`),
    );
    if (!at) return null;
    const r = await screenRect();
    return {
      x: r.left + (at.col + offset + 0.5) * (r.width / grid.cols),
      y: r.top + (at.row + 0.5) * (r.height / grid.rows),
    };
  };
  const mouse = (type, p, extra = {}) =>
    S("Input.dispatchMouseEvent", { type, x: p.x, y: p.y, button: "none", ...extra });
  const hoverState = () =>
    evalJs(`JSON.stringify({
      title: document.querySelector('.terminal-host .xterm')?.getAttribute('title') ?? null,
      pointer: !!document.querySelector('.terminal-host .xterm-screen.xterm-cursor-pointer'),
    })`).then(JSON.parse);
  const hover = async (needle, offset = 0) => {
    const p = await cellOf(needle, offset);
    if (!p) return { p: null, state: null };
    await mouse("mouseMoved", { x: p.x - 40, y: p.y });
    await mouse("mouseMoved", p);
    let state = await hoverState();
    for (let i = 0; i < 20 && !state.title; i++) {
      await sleep(100);
      state = await hoverState();
    }
    return { p, state };
  };
  const click = async (p) => {
    await mouse("mousePressed", p, { button: "left", buttons: 1, clickCount: 1 });
    await mouse("mouseReleased", p, { button: "left", buttons: 0, clickCount: 1 });
  };
  const nextDownload = async (since) => {
    for (let i = 0; i < 60; i++) {
      const fresh = events.slice(since);
      const begin = fresh.find((e) => e.method === "Browser.downloadWillBegin");
      const done =
        begin &&
        fresh.find(
          (e) =>
            e.method === "Browser.downloadProgress" &&
            e.params.guid === begin.params.guid &&
            e.params.state === "completed",
        );
      if (done) {
        return {
          name: begin.params.suggestedFilename,
          bytes: fs.readFileSync(join(downloadDir, begin.params.guid)),
        };
      }
      await sleep(100);
    }
    return null;
  };

  // ── 1: a link drawn as its label alone ────────────────────────────────────
  {
    const { p, state } = await hover("front", 2);
    check("hovering the underlined label links the file it names", state?.pointer && /momo-front\.png/.test(state.title ?? ""), JSON.stringify(state));
    const since = events.length;
    if (p) await click(p);
    await savePreview(page);
    const dl = await nextDownload(since);
    await escapePreview(page);
    check("clicking the label previews that file, to download", dl && dl.bytes.equals(TINY_PNG) && dl.name === "momo-front.png", dl ? `${dl.name} ${dl.bytes.length}B` : "no download");
  }
  {
    const { state } = await hover("Use", 1);
    check("the plain text around it is no link", state && !state.pointer && !state.title, JSON.stringify(state));
  }

  // ── 2: a path broken after a hyphen, short of the edge ────────────────────
  {
    const { p, state } = await hover("back.png", 2);
    check("the path's second row links the joined path", state?.pointer && /momo-back\.png/.test(state.title ?? ""), JSON.stringify(state));
    const since = events.length;
    if (p) await click(p);
    await savePreview(page);
    const dl = await nextDownload(since);
    await escapePreview(page);
    check("clicking it previews the file, to download", dl && dl.bytes.toString() === BACK_BYTES, dl ? `${dl.name} ${dl.bytes.length}B` : "no download");
  }
  {
    const { state } = await hover("/momo-", 1);
    check("…and so does its first row", /momo-back\.png/.test(state?.title ?? ""), JSON.stringify(state));
  }

  // ── 3: a web link, drawn as an OSC 8 hyperlink and redrawn under the pointer
  {
    await chrome.send("Target.setDiscoverTargets", { discover: true });
    const { p, state } = await hover("列对", 1);
    check(
      "hovering the web link shows where it goes",
      state?.pointer && state.title === `Open ${WEB_URL} in a new tab`,
      JSON.stringify(state),
    );
    const since = events.length;
    if (p) await click(p);
    const opened = new Set();
    for (let i = 0; i < 40; i++) {
      for (const e of events.slice(since)) {
        const t = e.params?.targetInfo;
        if (t?.type === "page" && t.url === WEB_URL) opened.add(t.targetId);
      }
      if (opened.size > 0 && i >= 5) break;
      await sleep(100);
    }
    check("clicking it opens the page in one new tab", opened.size === 1, `${opened.size} tab(s)`);
    check("…without a dialog first", dialogs.length === 0, JSON.stringify(dialogs));
    for (const targetId of opened) await chrome.send("Target.closeTarget", { targetId }).catch(() => {});
    check(
      "no press on a link reached the TUI",
      !(await evalJs(`document.querySelector('.terminal-host .xterm-rows').textContent.includes('PRESSES')`)),
    );
  }

  await chrome.send("Target.closeTarget", { targetId: page.targetId }).catch(() => {});
  chrome.ws.close();
  return report("a Codex session's file links download and its web links open");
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

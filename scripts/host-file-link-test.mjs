// Headless-Chrome proof of the terminal's host-file links: a path a session
// prints is underlined on hover and, on click, downloads the file from the
// daemon host (POST …/files/stat + GET …/files/download; client
// terminalLinks.ts / terminalPaths.ts). An image, HTML page, video or sound
// opens in a preview dialog first (ImagePreviewModal.tsx, PagePreviewModal.tsx,
// VideoPreviewModal.tsx, AudioPreviewModal.tsx), which has the download button.
//
// The session is a real shell printing real paths, in two rounds:
//
//   1. Plain shell output: a cwd-relative path, an absolute one, and a path that
//      names nothing (which must NOT become a link).
//   2. What Claude Code does (session 12c4779e, the case that motivated this): a
//      path too long for the row, cut at the last column and continued on the
//      next row after an indent — two unrelated rows as far as xterm knows —
//      printed while the app holds SGR any-motion mouse reporting
//      (?1000h ?1003h ?1006h). Clicking it must download the joined path, and
//      the press must never be reported to the app.
//
// Between the two (round 1b), paths with spaces in them (session 1eaa9c04:
// `reports/TTS landscape and Chinese dialects.md`): one on a single row,
// hovered on a word in the middle, and one a TUI word-wrapped at one of its
// spaces onto a second row, the way Claude Code wraps text. And (round 1c) a path
// right after a full-width colon (session c07f04a7), as Chinese text prints one,
// and (round 1d) a pointer that moves on before the daemon has answered. And
// (round 1e) an HTML page: it must find the files around it, and must not reach
// the daemon's API, this client, or the local network. And (round 1f) a video,
// which must play and seek, and one that no browser can play. And (round 1g) the
// same for a sound. And (round 1h) a table drawn the way agy draws one (session
// 3dc154c5): each path is an OSC 8 `file://` hyperlink, cut to its column's width.
//
//   cargo build -p asm-daemon && (cd client && npm run build)
//   node scripts/host-file-link-test.mjs     # sandboxed: daemon + chrome
//
// The app is served same-origin on loopback (no token). See testenv.mjs.

import fs from "node:fs";
import http from "node:http";
import { join } from "node:path";
import { randomBytes } from "node:crypto";
import { crc32, deflateSync } from "node:zlib";
import { createSandbox, checker, escapePreview, makeWav, savePreview, sleep, TINY_PNG, TINY_WEBM } from "./lib/testenv.mjs";

/** A real PNG of the given size: a gray gradient. */
function makePng(width, height) {
  const chunk = (type, data) => {
    const body = Buffer.concat([Buffer.from(type, "latin1"), data]);
    const out = Buffer.alloc(body.length + 8);
    out.writeUInt32BE(data.length, 0);
    body.copy(out, 4);
    out.writeUInt32BE(crc32(body), body.length + 4);
    return out;
  };
  const head = Buffer.alloc(13);
  head.writeUInt32BE(width, 0);
  head.writeUInt32BE(height, 4);
  head[8] = 8; // bits per sample; color type 0 is gray
  const rows = Buffer.alloc((width + 1) * height);
  for (let y = 0; y < height; y++) rows.fill(Math.floor((y / height) * 255), y * (width + 1) + 1, (y + 1) * (width + 1));
  return Buffer.concat([
    Buffer.from("89504e470d0a1a0a", "hex"),
    chunk("IHDR", head),
    chunk("IDAT", deflateSync(rows)),
    chunk("IEND", Buffer.alloc(0)),
  ]);
}

const { check, report } = checker();
const sb = await createSandbox("asm-links");

async function main() {
  await sb.startAppDaemon();

  // round-1 files: one under the session cwd, one far outside it
  fs.mkdirSync(join(sb.cwd, "shots"), { recursive: true });
  fs.writeFileSync(join(sb.cwd, "shots", "menu.png"), TINY_PNG);
  fs.mkdirSync(join(sb.tmp, "out"), { recursive: true });
  const absPath = join(sb.tmp, "out", "report.bin");
  const absBytes = randomBytes(70_000);
  fs.writeFileSync(absPath, absBytes);

  const { session } = await sb.api("/api/sessions", {
    method: "POST",
    body: JSON.stringify({ agent_plugin_id: "shell", cwd: sb.cwd }),
  });
  check("shell session created", session.status === "running", session.id.slice(0, 8));

  const chrome = await sb.startChrome();
  // Browser-level CDP events (downloads) — cdpConnect only routes replies.
  const events = [];
  chrome.ws.addEventListener("message", (ev) => {
    const m = JSON.parse(ev.data);
    if (m.method) events.push(m);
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
  // Tap every frame the client sends: resize frames give the grid size, and
  // input frames are where a mouse report to the app would show up.
  await S("Page.addScriptToEvaluateOnNewDocument", {
    source: `window.__sent = [];
      const send = WebSocket.prototype.send;
      WebSocket.prototype.send = function (d) {
        if (typeof d === "string") window.__sent.push(d);
        return send.call(this, d);
      };
      // Round 1d: how much longer the daemon takes to answer, in ms.
      window.__statDelay = 0;
      const realFetch = window.fetch;
      window.fetch = async (url, init) => {
        if (window.__statDelay && String(url).includes("/files/stat")) {
          await new Promise((r) => setTimeout(r, window.__statDelay));
        }
        return realFetch(url, init);
      };`,
  });
  await S("Page.navigate", { url: `${sb.http}/` });

  check("session row rendered", await waitFor("!!document.querySelector('.session-row')"));
  await evalJs("document.querySelector('.session-row').click()");
  check(
    "terminal attached",
    await waitFor(`window.__sent.some((f) => JSON.parse(f).t === "r")`),
  );
  const grid = JSON.parse(
    await evalJs(
      `JSON.stringify(window.__sent.map((f) => JSON.parse(f)).filter((f) => f.t === "r").at(-1))`,
    ),
  );
  check("terminal grid known", grid.cols > 20 && grid.rows > 5, `${grid.cols}x${grid.rows}`);

  // ── page helpers ───────────────────────────────────────────────────────────
  const screenRect = async () =>
    JSON.parse(
      await evalJs(
        `JSON.stringify(document.querySelector('.terminal-host .xterm-screen').getBoundingClientRect())`,
      ),
    );
  /** Client px of the middle of the cell holding `needle`'s `offset`-th char. */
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
  /** Hover `needle` and wait for the link to come up (the stat is a round trip). */
  const hover = async (needle, offset = 0) => {
    const p = await cellOf(needle, offset);
    if (!p) return { p: null, state: null };
    await mouse("mouseMoved", { x: p.x - 40, y: p.y }); // arrive from elsewhere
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
  /** Wait for the next completed download; returns its bytes and suggested name. */
  const nextDownload = async (since) => {
    for (let i = 0; i < 60; i++) {
      const fresh = events.slice(since);
      const begin = fresh.find((e) => e.method === "Browser.downloadWillBegin");
      const done = begin &&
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
  const type = async (line) => {
    await S("Input.insertText", { text: line });
    // A real Enter: insertText's "\n" only echoes (see ui-repro notes).
    for (const t of ["keyDown", "keyUp"]) {
      await S("Input.dispatchKeyEvent", { type: t, key: "Enter", code: "Enter", windowsVirtualKeyCode: 13, text: t === "keyDown" ? "\r" : undefined });
    }
  };

  // Focus the terminal by clicking empty space at the bottom of the screen.
  const r0 = await screenRect();
  await click({ x: r0.left + r0.width / 2, y: r0.bottom - 5 });
  await evalJs(`document.querySelector('.terminal-host textarea')?.focus(), true`);

  // ── round 1: plain shell output ────────────────────────────────────────────
  fs.writeFileSync(
    join(sb.cwd, "a.sh"),
    [
      `printf 'REL saved shots/menu.png.\\n'`,
      `printf 'ABS %s\\n' '${absPath}'`,
      `printf 'NEG /nonexistent/nope.png\\n'`,
    ].join("\n") + "\n",
  );
  await type("sh a.sh");
  check("round-1 output rendered", await waitFor(`document.querySelector('.terminal-host .xterm-rows')?.textContent.includes('NEG /nonexistent')`));

  {
    const { p, state } = await hover("shots/menu.png", 3);
    check("relative path: hover makes it a link", state?.pointer && /menu\.png/.test(state.title ?? ""), JSON.stringify(state));
    const since = events.length;
    await click(p);
    check("relative path: click opens the image preview", await waitFor("document.querySelector('.image-modal img')?.naturalWidth === 1"));
    await sleep(300);
    check("image preview: nothing is downloaded until asked", !events.slice(since).some((e) => e.method === "Browser.downloadWillBegin"));
    await savePreview(page);
    const dl = await nextDownload(since);
    check("image preview: Download saves the file", dl && dl.bytes.equals(TINY_PNG), dl ? `${dl.name} ${dl.bytes.length}B` : "no download");
    check("image preview: saved under its own name", dl?.name === "menu.png", dl?.name);
    await evalJs("[...document.querySelectorAll('.image-modal .btn')].at(-1)?.click(), true");
    check("image preview: its close button closes it", await waitFor("!document.querySelector('.image-modal')"));
    check("image preview: closing gives the keyboard back to the terminal", await evalJs("!!document.activeElement?.closest('.terminal-host')"));
  }
  {
    const { p, state } = await hover(absPath, 5);
    check("absolute path outside the cwd: link with its size", /report\.bin \(68\.4 KB\)/.test(state?.title ?? ""), state?.title);
    const since = events.length;
    await click(p);
    const dl = await nextDownload(since);
    check("absolute path: click downloads the exact bytes", dl && dl.bytes.equals(absBytes), dl ? `${dl.bytes.length}B` : "no download");
  }
  {
    const { state } = await hover("/nonexistent/nope.png", 4);
    check("a path that names nothing is not a link", state && !state.pointer && !state.title, JSON.stringify(state));
  }

  // ── round 1b: paths with spaces ────────────────────────────────────────────
  const spacedName = "TTS landscape and Chinese dialects.md";
  fs.mkdirSync(join(sb.tmp, "reports"), { recursive: true });
  const spacedPath = join(sb.tmp, "reports", spacedName);
  const spacedBytes = randomBytes(3000);
  fs.writeFileSync(spacedPath, spacedBytes);
  // Long enough that `  Report: <path>` overflows the row by a few words, so
  // the wrap falls on one of the path's own spaces.
  const wrapLeaf = "accent notes for Lamy and Momo.md";
  const wrapDir = join(sb.tmp, "w" + "x".repeat(Math.max(1, grid.cols - 4 - join(sb.tmp, "w/").length - wrapLeaf.length)));
  fs.mkdirSync(wrapDir, { recursive: true });
  const wrapSpaced = join(wrapDir, wrapLeaf);
  const wrapSpacedBytes = randomBytes(2000);
  fs.writeFileSync(wrapSpaced, wrapSpacedBytes);
  // Claude Code's layout: two columns of indent, words moved whole to the next
  // row once they no longer fit, each row ended by CR LF (so not isWrapped).
  const tuiRows = [""];
  for (const word of `Report: ${wrapSpaced}`.split(" ")) {
    const cur = tuiRows[tuiRows.length - 1];
    if (cur && cur.length + 1 + word.length > grid.cols - 2) tuiRows.push(word);
    else tuiRows[tuiRows.length - 1] = cur ? `${cur} ${word}` : word;
  }
  check("spaced fixture wraps at one of its own spaces", tuiRows.length === 2 && tuiRows[0].includes(wrapDir), JSON.stringify(tuiRows));
  fs.writeFileSync(
    join(sb.cwd, "c.sh"),
    [
      `printf 'Report: %s\\n' '${spacedPath}'`,
      ...tuiRows.map((r) => `printf '  %s\\r\\n' '${r}'`),
      `printf 'SPACED-DONE\\n'`,
    ].join("\n") + "\n",
  );
  await type("sh c.sh");
  check("round-1b output rendered", await waitFor(`document.querySelector('.terminal-host .xterm-rows')?.textContent.includes('SPACED-DONE')`));
  {
    // On "landscape": a word in the middle, which alone is no path at all.
    const { p, state } = await hover("landscape", 3);
    check("path with spaces: hovering a middle word links the whole path", state?.pointer && (state.title ?? "").includes(spacedName), JSON.stringify(state));
    const since = events.length;
    await click(p);
    const dl = await nextDownload(since);
    check("path with spaces: click downloads the file", dl && dl.bytes.equals(spacedBytes), dl ? `${dl.name} ${dl.bytes.length}B` : "no download");
    check("path with spaces: saved under its own name", dl?.name === spacedName, dl?.name);
  }
  {
    const tail = tuiRows[1];
    const { p, state } = await hover(tail, Math.floor(tail.length / 2));
    check("path wrapped at a space: its second row links the whole path", state?.pointer && (state.title ?? "").includes(wrapLeaf), JSON.stringify(state));
    const since = events.length;
    await click(p);
    const dl = await nextDownload(since);
    check("path wrapped at a space: click downloads the joined file", dl && dl.bytes.equals(wrapSpacedBytes), dl ? `${dl.name} ${dl.bytes.length}B` : "no download");
  }

  // ── round 1c: a path run into CJK text ─────────────────────────────────────
  const cjkPath = join(sb.tmp, "out", "office-O2.png");
  const cjkBytes = makePng(941, 1672); // a phone screen's shape, taller than the window
  fs.writeFileSync(cjkPath, cjkBytes);
  fs.writeFileSync(join(sb.cwd, "d.sh"), `printf -- '- 窄长手机比例：%s\\nCJK-DONE\\n' '${cjkPath}'\n`);
  await type("sh d.sh");
  check("round-1c output rendered", await waitFor(`document.querySelector('.terminal-host .xterm-rows')?.textContent.includes('CJK-DONE')`));
  {
    // cellOf counts characters; the 7 wide ones before the path take 2 cells.
    const { p, state } = await hover(cjkPath, 7 + 5);
    check("path after a full-width colon: hover makes it a link", state?.pointer && /office-O2\.png/.test(state.title ?? ""), JSON.stringify(state));
    const since = events.length;
    await click(p);
    check("path after a full-width colon: click opens its preview", await waitFor("document.querySelector('.image-modal img')?.naturalHeight === 1672"));
    const fit = JSON.parse(await evalJs(`JSON.stringify((() => {
      const img = document.querySelector('.image-modal img').getBoundingClientRect();
      const view = document.querySelector('.image-modal .diff-view');
      return { w: img.width, h: img.height, top: img.top, bottom: img.bottom, win: innerHeight, scrolls: view.scrollHeight > view.clientHeight };
    })())`));
    check(
      "image preview: a tall image fits the window whole, in proportion",
      fit.top >= 0 && fit.bottom <= fit.win && !fit.scrolls && Math.abs(fit.w / fit.h - 941 / 1672) < 0.01,
      JSON.stringify(fit),
    );
    await savePreview(page);
    const dl = await nextDownload(since);
    check("path after a full-width colon: Download saves the file", dl && dl.bytes.equals(cjkBytes), dl ? `${dl.name} ${dl.bytes.length}B` : "no download");
    check("image preview: Escape closes it", await escapePreview(page));
  }

  // ── round 1d: the daemon answers after the pointer has moved on ────────────
  fs.writeFileSync(join(sb.cwd, "slow-a.txt"), "a");
  fs.writeFileSync(join(sb.cwd, "slow-b.txt"), "b");
  fs.writeFileSync(join(sb.cwd, "e.sh"), `printf 'some words before slow-a.txt\\nmore words before slow-b.txt\\nSLOW-DONE\\n'\n`);
  await type("sh e.sh");
  check("round-1d output rendered", await waitFor(`document.querySelector('.terminal-host .xterm-rows')?.textContent.includes('SLOW-DONE')`));
  await evalJs("window.__statDelay = 500");
  {
    await mouse("mouseMoved", await cellOf("some words before", 2));
    await mouse("mouseMoved", await cellOf("slow-a.txt", 3)); // and rests there
    const early = await hoverState();
    check(
      "slow answer: a pointer already resting on the path gets its link",
      !early.title && (await waitFor(`/slow-a\\.txt/.test(document.querySelector('.terminal-host .xterm')?.title ?? "")`, 3000)),
      JSON.stringify([early, await hoverState()]),
    );
  }
  {
    await mouse("mouseMoved", await cellOf("slow-b.txt", 3));
    await mouse("mouseMoved", await cellOf("SLOW-DONE", 3));
    await sleep(1200);
    const state = await hoverState();
    check("slow answer: a pointer that has left the row gets none", !state.title && !state.pointer, JSON.stringify(state));
  }
  await evalJs("window.__statDelay = 0");

  // ── round 1e: an HTML page and the files around it ─────────────────────────
  // Another service on the local network, open to any origin.
  let lanHits = 0;
  const lan = http.createServer((_req, res) => {
    lanHits++;
    res.writeHead(200, { "access-control-allow-origin": "*" }).end("lan");
  });
  await new Promise((r) => lan.listen(0, "127.0.0.1", r));
  const pageDir = join(sb.cwd, "docs", "report");
  fs.mkdirSync(join(pageDir, "img"), { recursive: true });
  fs.writeFileSync(join(sb.cwd, ".env"), "SECRET=1");
  fs.writeFileSync(join(pageDir, "style.css"), "h1 { color: rgb(1, 2, 3); }");
  fs.writeFileSync(join(pageDir, "dep.mjs"), "export const dep = 'module';");
  fs.writeFileSync(join(pageDir, "data.json"), '{"n":7}');
  fs.writeFileSync(join(pageDir, "img", "b 2.png"), TINY_PNG);
  fs.writeFileSync(join(pageDir, "next.html"), "<p id=next>next page</p>");
  fs.writeFileSync(
    join(pageDir, "app.mjs"),
    `import { dep } from "./dep.mjs";
    const tried = (f) => Promise.resolve().then(f).then((v) => "ok " + v, (e) => "refused " + e.name + " " + e.message.slice(0, 20));
    const image = (src) => new Promise((ok, no) => {
      const i = new Image();
      i.onload = () => ok(i.naturalWidth);
      i.onerror = () => no(new Error("no image"));
      i.src = src;
    });
    const text = (url, init) => fetch(url, init).then((r) => r.ok ? r.text() : Promise.reject(new Error(r.status)));
    const socket = (path) => new Promise((ok, no) => {
      const w = new WebSocket(new URL(path, location.href).href.replace("http", "ws"));
      w.onopen = () => ok("open");
      w.onerror = () => no(new Error("no socket"));
    });
    const result = {
      dep,
      style: getComputedStyle(document.querySelector("h1")).color,
      above: await tried(() => image("../../shots/menu.png")),
      built: await tried(() => image("img/" + ["b", 2].join(" ") + ".png")),
      json: await tried(() => text("data.json")),
      env: await tried(() => text("../../.env")),
      api: await tried(() => text("/api/sessions")),
      stream: await tried(() => socket("/api/sessions/${session.id}/stream")),
      lan: await tried(() => text("http://127.0.0.1:${lan.address().port}/")),
      storage: await tried(() => localStorage.length),
      // In a tab of its own there is no client around it.
      client: await tried(() => parent === window ? Promise.reject(new Error("no parent")) : parent.document.title),
    };
    // Blind: the answer can't be read, so the session list tells.
    await fetch("/api/sessions/${session.id}/stop?force=true", { method: "POST", mode: "no-cors" }).catch(() => {});
    document.documentElement.dataset.result = JSON.stringify(result);`,
  );
  const pageHtml = `<!DOCTYPE html><meta charset="utf-8"><title>Report</title>
    <link rel="stylesheet" href="style.css"><h1>Report</h1><a href="next.html">next</a>
    <script type="module" src="app.mjs"></script>`;
  fs.writeFileSync(join(pageDir, "index.html"), pageHtml);
  fs.writeFileSync(join(sb.cwd, "f.sh"), `printf 'Report: docs/report/index.html\\nPAGE-DONE\\n'\n`);
  await type("sh f.sh");
  check("round-1e output rendered", await waitFor(`document.querySelector('.terminal-host .xterm-rows')?.textContent.includes('PAGE-DONE')`));
  {
    const { p, state } = await hover("docs/report/index.html", 5);
    check("html page: the link offers a preview", /^Preview index\.html/.test(state?.title ?? ""), state?.title);
    const since = events.length;
    await click(p);
    check("html page: click opens it in the dialog", await waitFor("!!document.querySelector('.page-modal iframe')"));
    // Chrome gives a sandboxed frame its own process, hence its own target.
    const inFrame = async (expression) => {
      const { targetInfos } = await chrome.send("Target.getTargets");
      const frame = targetInfos.find((t) => t.type === "iframe" && t.url.includes("/api/preview/"));
      if (!frame) return null;
      const { sessionId } = await chrome.send("Target.attachToTarget", { targetId: frame.targetId, flatten: true });
      const { result } = await chrome.send("Runtime.evaluate", { expression, returnByValue: true }, sessionId);
      await chrome.send("Target.detachFromTarget", { sessionId });
      return result.value;
    };
    const waitFrame = async (expression) => {
      for (let i = 0; i < 40; i++) {
        const v = await inFrame(expression).catch(() => null);
        if (v) return v;
        await sleep(200);
      }
      return null;
    };
    const verify = (where, json) => {
      const r = JSON.parse(json ?? "{}");
      check(`html page, ${where}: its style sheet and modules load`, r.style === "rgb(1, 2, 3)" && r.dep === "module", JSON.stringify([r.style, r.dep]));
      check(`html page, ${where}: images load, from a folder above and by a built path`, r.above === "ok 1" && r.built === "ok 1", JSON.stringify([r.above, r.built]));
      check(`html page, ${where}: it can fetch a file next to it`, r.json === 'ok {"n":7}', r.json);
      const refused = ["env", "api", "stream", "lan", "storage", "client"].map((k) => [k, r[k]]);
      check(`html page, ${where}: refused hidden files, the API, the network and this client`, refused.every(([, v]) => v?.startsWith("refused ")), JSON.stringify(refused));
    };
    verify("in the dialog", await waitFrame("document.documentElement.dataset.result"));
    const url = await evalJs("document.querySelector('.page-modal a.btn')?.href");
    const tab = await chrome.openPage(url);
    await tab.waitFor("!!document.documentElement.dataset.result");
    verify("in a new tab", await tab.evalJs("document.documentElement.dataset.result"));
    await chrome.send("Target.closeTarget", { targetId: tab.targetId });
    check("html page: nothing reached the local network", lanHits === 0, `${lanHits} requests`);
    const { sessions } = await sb.api("/api/sessions");
    check("html page: it could not stop its session", sessions.find((s) => s.id === session.id)?.status === "running");

    const shape = JSON.parse(await evalJs(`JSON.stringify((() => {
      const f = document.querySelector('.page-frame').getBoundingClientRect();
      return { w: f.width, h: f.height, bottom: f.bottom, win: [innerWidth, innerHeight] };
    })())`));
    check("html page: it gets most of the window, and fits it", shape.bottom <= shape.win[1] && shape.w > shape.win[0] * 0.9 && shape.h > shape.win[1] * 0.8, JSON.stringify(shape));
    await inFrame("document.querySelector('a').click()");
    check("html page: a link to the page next to it works", (await waitFrame("document.querySelector('#next')?.textContent")) === "next page");

    check("html page: nothing is downloaded until asked", !events.slice(since).some((e) => e.method === "Browser.downloadWillBegin"));
    await evalJs("document.querySelector('.page-modal .btn.primary').click(), true");
    const dl = await nextDownload(since);
    check("html page: Download saves the page", dl?.name === "index.html" && dl.bytes.toString() === pageHtml, dl?.name);
    await evalJs("[...document.querySelectorAll('.page-modal .btn')].at(-1)?.click(), true");
    check(
      "html page: closing gives the keyboard back to the terminal",
      (await waitFor("!document.querySelector('.page-modal')")) && (await evalJs("!!document.activeElement?.closest('.terminal-host')")),
    );
  }
  lan.close();

  // ── round 1f: a video ──────────────────────────────────────────────────────
  fs.writeFileSync(join(sb.cwd, "shots", "turn table.webm"), TINY_WEBM);
  const badVideo = join(sb.tmp, "out", "broken.mp4"); // outside the cwd
  fs.writeFileSync(badVideo, randomBytes(3000));
  fs.writeFileSync(join(sb.cwd, "v.sh"), `printf 'Clip: "shots/turn table.webm"\\nCut:\\n${badVideo}\\nCLIP-DONE\\n'\n`);
  await type("sh v.sh");
  check("round-1f output rendered", await waitFor(`document.querySelector('.terminal-host .xterm-rows')?.textContent.includes('CLIP-DONE')`));
  {
    const { p, state } = await hover("shots/turn table.webm", 2);
    check("video: the link offers a preview", /^Preview turn table\.webm/.test(state?.title ?? ""), state?.title);
    const since = events.length;
    await click(p);
    // Resolves to what it did: the last frame it could show, after playing from 1.5 s.
    const play = `(async () => {
      const v = document.querySelector("video");
      v.muted = true;
      v.currentTime = 1.5;
      await new Promise((r) => v.addEventListener("seeked", r, { once: true }));
      const from = v.currentTime;
      await v.play();
      await new Promise((r) => v.addEventListener("ended", r, { once: true }));
      return JSON.stringify({ size: [v.videoWidth, v.videoHeight], from, to: v.currentTime });
    })()`;
    const played = (json) => {
      const r = JSON.parse(json);
      return r.size.join() === "64,48" && Math.abs(r.from - 1.5) < 0.05 && r.to > 1.7;
    };
    check("video: click opens it in the dialog", await waitFor("document.querySelector('.video-modal video')?.readyState >= 1"));
    check("video: it waits to be played", await evalJs("document.querySelector('.video-modal video').paused"));
    const inDialog = await evalJs(play);
    check("video: it seeks and plays", played(inDialog), inDialog);
    const tab = await chrome.openPage(await evalJs("document.querySelector('.video-modal a.btn')?.href"));
    await tab.waitFor("document.querySelector('video')?.readyState >= 1");
    const inTab = await tab.evalJs(play);
    check("video: it plays in a new tab too", played(inTab), inTab);
    await chrome.send("Target.closeTarget", { targetId: tab.targetId });
    check("video: nothing is downloaded until asked", !events.slice(since).some((e) => e.method === "Browser.downloadWillBegin"));
    await evalJs("document.querySelector('.video-modal .btn.primary').click(), true");
    const dl = await nextDownload(since);
    check("video: Download saves it", dl?.name === "turn table.webm" && dl.bytes.equals(TINY_WEBM), dl?.name);
    check("video: Escape closes it", await escapePreview(page));
  }
  {
    const { p } = await hover("out/broken.mp4", 5);
    await click(p);
    check("video: one that can't be played says so", await waitFor("/can't play this file/.test(document.querySelector('.video-modal')?.textContent)"));
    await escapePreview(page);
  }

  // ── round 1g: a sound ──────────────────────────────────────────────────────
  const wav = makeWav();
  fs.writeFileSync(join(sb.cwd, "shots", "voice over.wav"), wav);
  fs.writeFileSync(join(sb.tmp, "out", "broken.mp3"), Buffer.alloc(3000));
  fs.writeFileSync(join(sb.cwd, "s.sh"), `printf 'Sound: "shots/voice over.wav"\\nBad:\\n${join(sb.tmp, "out", "broken.mp3")}\\nSOUND-DONE\\n'\n`);
  await type("sh s.sh");
  check("round-1g output rendered", await waitFor(`document.querySelector('.terminal-host .xterm-rows')?.textContent.includes('SOUND-DONE')`));
  {
    const { p, state } = await hover("shots/voice over.wav", 2);
    check("sound: the link offers a preview", /^Preview voice over\.wav/.test(state?.title ?? ""), state?.title);
    const since = events.length;
    await click(p);
    check("sound: click opens it in the dialog", await waitFor("document.querySelector('.audio-modal audio')?.readyState >= 1"));
    check("sound: it waits to be played", await evalJs("document.querySelector('.audio-modal audio').paused"));
    const played = await evalJs(`(async () => {
      const a = document.querySelector(".audio-modal audio");
      a.muted = true;
      a.currentTime = 1.5;
      await new Promise((r) => a.addEventListener("seeked", r, { once: true }));
      const from = a.currentTime;
      await a.play();
      await new Promise((r) => a.addEventListener("ended", r, { once: true }));
      return JSON.stringify({ length: a.duration, from, to: a.currentTime });
    })()`);
    const r = JSON.parse(played);
    check("sound: it seeks and plays", r.length === 2 && Math.abs(r.from - 1.5) < 0.05 && r.to > 1.7, played);
    const box = JSON.parse(await evalJs(`JSON.stringify((() => {
      const a = document.querySelector(".audio-modal audio").getBoundingClientRect();
      const d = document.querySelector(".audio-modal").getBoundingClientRect();
      return { player: [a.width, a.height], dialog: [d.width, d.height], inside: a.left >= d.left && a.right <= d.right && a.bottom <= d.bottom };
    })())`));
    check("sound: the player has room for its controls", box.inside && box.player[0] > 400 && box.player[1] >= 40, JSON.stringify(box));
    check("sound: nothing is downloaded until asked", !events.slice(since).some((e) => e.method === "Browser.downloadWillBegin"));
    await evalJs("document.querySelector('.audio-modal .btn.primary').click(), true");
    const dl = await nextDownload(since);
    check("sound: Download saves it", dl?.name === "voice over.wav" && dl.bytes.equals(wav), dl?.name);
    check("sound: Escape closes it", await escapePreview(page));
  }
  {
    const { p } = await hover("out/broken.mp3", 5);
    await click(p);
    check("sound: one that can't be played says so", await waitFor("/can't play this file/.test(document.querySelector('.audio-modal')?.textContent)"));
    await escapePreview(page);
  }

  // ── round 1h: file hyperlinks in a table ───────────────────────────────────
  // No piece of a path on screen names a file; only the hyperlink's target does.
  fs.mkdirSync(join(sb.cwd, "work", "turn arounds"), { recursive: true });
  const sleevePath = join(sb.cwd, "work", "turn arounds", "05_outer_sleeve_left.png");
  fs.writeFileSync(sleevePath, TINY_PNG);
  const notesPath = join(sb.cwd, "work", "notes.txt");
  fs.writeFileSync(notesPath, "declared\n");
  fs.writeFileSync(join(sb.cwd, "work", "decoy.txt"), "printed\n");
  // (No spaces in the labels hovered below: xterm draws an underlined one as a
  // non-breaking space, which `cellOf` would not find.)
  // agy's escapes: blue underlined text, the same id on every row of a link.
  const osc8 = (id, uri, text) => `\x1b[34;4m\x1b]8;id=${id};${uri}\x07${text}\x1b[m\x1b]8;;\x07`;
  const sleeveUri = `file://${encodeURI(sleevePath)}`;
  const jsUri = "javascript:document.title='ran'";
  fs.writeFileSync(
    join(sb.cwd, "table.txt"),
    [
      `  Part    │ Views                │ Note`,
      `  ────────┼──────────────────────┼──────`,
      `  Sleeve  │ ${osc8("jk1", sleeveUri, "work/turn arounds/05")} │ left`,
      `          │ ${osc8("jk1", sleeveUri, "_outer_sleeve_left.p")} │ only`,
      `          │ ${osc8("jk1", sleeveUri, "ng")}                   │`,
      `  Lines   │ ${osc8("jk2", `file://${notesPath}#L1-L3`, "work/decoy.txt")}       │`,
      `  Gone    │ ${osc8("jk3", `file://${join(sb.cwd, "work", "gone.png")}`, "no-such-picture")}      │`,
      `  Script  │ ${osc8("jk4", jsUri, "run-me")}               │`,
      `TABLE-DONE`,
    ].join("\n") + "\n",
  );
  await type("clear; cat table.txt");
  check("round-1h output rendered", await waitFor(`document.querySelector('.terminal-host .xterm-rows')?.textContent.includes('TABLE-DONE')`));
  for (const [where, piece] of [["first", "arounds/05"], ["second", "_outer_sleeve_left.p"], ["last", "ng   "]]) {
    const { p, state } = await hover(piece, 1);
    check(`table: the ${where} row of a cut path links the file`, state?.pointer && /^Preview 05_outer_sleeve_left\.png/.test(state.title ?? ""), JSON.stringify(state));
    if (p) await click(p);
    check(`table: a click on its ${where} row opens it`, await waitFor("document.querySelector('.image-modal img')?.naturalWidth === 1"));
    await escapePreview(page);
  }
  {
    const { p, state } = await hover("work/decoy.txt", 3);
    check("table: the hyperlink's target wins over the text's path", /notes\.txt/.test(state?.title ?? ""), JSON.stringify(state));
    const since = events.length;
    if (p) await click(p);
    const dl = await nextDownload(since);
    check("table: a target with line numbers downloads its file", dl?.name === "notes.txt" && dl.bytes.toString() === "declared\n", dl?.name);
  }
  {
    const { state } = await hover("no-such-picture", 2);
    check("table: a hyperlink to a missing file is not a link", state && !state.pointer && !state.title, JSON.stringify(state));
  }
  {
    const { state } = await hover("Sleeve", 2);
    check("table: the other cells are not links", state && !state.pointer && !state.title, JSON.stringify(state));
  }
  {
    const { p, state } = await hover("run-me", 2);
    if (p) await click(p);
    check("table: a script hyperlink is not a link", state && !state.pointer && !state.title && (await evalJs("document.title !== 'ran'")), JSON.stringify(state));
  }

  // ── round 2: Claude-style hard wrap under mouse reporting ──────────────────
  // A path longer than the row: `- ` + (cols-2) chars fill row one exactly,
  // the rest goes on row two after a two-space indent. The CR LF after a full
  // row leaves xterm's isWrapped false — only the TUI knows these belong together.
  const restLen = 24;
  const prefix = join(sb.tmp, "wrap") + "/";
  const leaf = "/deep-file.png";
  const padLen = grid.cols - 2 + restLen - prefix.length - leaf.length;
  const longDir = prefix + "d".repeat(Math.max(1, padLen));
  fs.mkdirSync(longDir, { recursive: true });
  const longPath = longDir + leaf;
  const wrapBytes = randomBytes(4096);
  fs.writeFileSync(longPath, wrapBytes);
  const head = longPath.slice(0, grid.cols - 2);
  const tail = longPath.slice(grid.cols - 2);
  check("fixture really needs two rows", head.length === grid.cols - 2 && tail.length > 0 && tail.length < grid.cols - 2, `${head.length}+${tail.length}`);
  fs.writeFileSync(
    join(sb.cwd, "b.sh"),
    [
      `printf '\\033[H\\033[2J'`,
      `printf 'Screenshots from the headless checks:\\n'`,
      `printf -- '- %s\\r\\n' '${head}'`,
      `printf '  %s\\n' '${tail}'`,
      // What Claude Code holds while it runs; -echo so reports aren't echoed.
      `printf '\\033[?1000h\\033[?1003h\\033[?1006h'`,
      `stty -echo`,
      `printf 'MODES-ON\\n'`,
      `sleep 600`,
    ].join("\n") + "\n",
  );
  await type("sh b.sh");
  check("round-2 output rendered", await waitFor(`document.querySelector('.terminal-host .xterm-rows')?.textContent.includes('MODES-ON')`));

  const sentBefore = await evalJs("window.__sent.length");
  {
    // Hover the CONTINUATION row: the link must still be the whole path.
    const { p, state } = await hover(tail, 2);
    check("wrapped path: hovering its second row links the joined path", state?.pointer && /deep-file\.png/.test(state.title ?? ""), JSON.stringify(state));
    const since = events.length;
    await click(p);
    // Its bytes are random, so there is nothing to show; the download stays.
    check("wrapped path: a .png that is no image says so", await waitFor("/can't be shown/.test(document.querySelector('.image-modal .diff-view')?.textContent ?? '')"));
    await savePreview(page);
    const dl = await nextDownload(since);
    check("wrapped path: Download saves the joined file", dl && dl.bytes.equals(wrapBytes), dl ? `${dl.name} ${dl.bytes.length}B` : "no download");
    const before = await evalJs("window.__sent.length");
    check("image preview: Escape closes it here too", await escapePreview(page));
    await sleep(200);
    const keys = JSON.parse(await evalJs(`JSON.stringify(window.__sent.slice(${before}))`)).map((f) => JSON.parse(f)).filter((f) => f.t === "i").map((f) => f.d);
    check("image preview: that Escape never reaches the app", !keys.includes("\x1b"), JSON.stringify(keys));
  }
  {
    // And from the first row's half.
    const { p, state } = await hover(head.slice(-12), 3);
    check("wrapped path: its first row is the same link", /deep-file\.png/.test(state?.title ?? ""), JSON.stringify(state));
    const since = events.length;
    await click(p);
    await savePreview(page);
    const dl = await nextDownload(since);
    check("wrapped path: a click on the first row opens it too", dl && dl.bytes.equals(wrapBytes), dl ? `${dl.bytes.length}B` : "no download");
    await escapePreview(page);
  }
  const sent = JSON.parse(await evalJs(`JSON.stringify(window.__sent.slice(${sentBefore}))`))
    .map((f) => JSON.parse(f))
    .filter((f) => f.t === "i")
    .map((f) => f.d)
    .join("");
  check("mouse reporting really was on (motion was reported)", /\x1b\[<35;\d+;\d+M/.test(sent), JSON.stringify(sent.slice(0, 60)));
  check("a click on a link is never reported to the app", !/\x1b\[<0;\d+;\d+[Mm]/.test(sent), JSON.stringify(sent.match(/\x1b\[<0;[^Mm]*[Mm]/g)));

  // A click off any link still reaches the app as usual.
  {
    // Mid-screen, on an empty row: the corner holds the 🧹/📎 buttons.
    const r = await screenRect();
    const p = { x: r.left + r.width / 2, y: r.top + r.height * 0.75 };
    const before = await evalJs("window.__sent.length");
    await mouse("mouseMoved", p);
    await click(p);
    await sleep(300);
    const after = JSON.parse(await evalJs(`JSON.stringify(window.__sent.slice(${before}))`))
      .map((f) => JSON.parse(f))
      .filter((f) => f.t === "i")
      .map((f) => f.d)
      .join("");
    check("a click elsewhere is still reported to the app", /\x1b\[<0;\d+;\d+M/.test(after), JSON.stringify(after.slice(0, 60)));
  }

  await chrome.send("Target.closeTarget", { targetId: page.targetId }).catch(() => {});
  chrome.ws.close();
  return report("printed host paths link, hover, and download — wrapped and under mouse reporting too");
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

// Headless-Chrome proof of the previews in the source control panel: a changed
// video or sound opens as a player for each of its versions, and an HTML page
// has a Preview tab next to Diff and Whole file, as Markdown does (client
// DiffModal.tsx, ChangePreview.tsx; daemon api/page_preview.rs, POST …/scm/page).
//
// A real repository: one commit, a second one, then uncommitted changes. The
// versions differ in ways a browser can tell (a sound's length, a page's text
// and style sheet), so each check knows which one it was shown.
//
//   cargo build -p asm-daemon && (cd client && npm run build)
//   node scripts/scm-preview-test.mjs        # sandboxed: daemon + chrome
//   ASM_TEST_SHOTS=<dir> node scripts/…      # also saves screenshots there

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import { join } from "node:path";
import { createSandbox, checker, makeWav, sleep, TINY_PNG, TINY_WEBM } from "./lib/testenv.mjs";

const { check, report } = checker();
const sb = await createSandbox("asm-scm-preview");
const git = (...args) => execFileSync("git", args, { cwd: sb.cwd, encoding: "utf8" }).trim();
const write = (name, data) => {
  fs.mkdirSync(join(sb.cwd, name, ".."), { recursive: true });
  fs.writeFileSync(join(sb.cwd, name), data);
};

/** A page that says which version it is, and what it could load and reach. */
const page = (version) => `<!doctype html><title>r</title><link rel="stylesheet" href="look.css">
<h1>${version}</h1><img src="../shots/a.png"><script>
addEventListener("load", async () => {
  const api = await fetch("/api/sessions").then((r) => r.status, () => "failed");
  document.documentElement.dataset.result = JSON.stringify({
    text: document.querySelector("h1").textContent,
    width: getComputedStyle(document.querySelector("h1")).width,
    image: document.querySelector("img").naturalWidth,
    api,
  });
});</script>`;
const look = (width) => `h1 { width: ${width}px }`;

async function main() {
  git("init", "-q", "-b", "main");
  git("config", "user.email", "test@example.com");
  git("config", "user.name", "test");
  write("docs/report.html", page("first"));
  write("docs/look.css", look(101));
  write("docs/gone.html", page("gone"));
  write("shots/a.png", TINY_PNG);
  write("media/clip.webm", TINY_WEBM);
  write("media/voice.wav", makeWav(1));
  write("notes.md", "# one\n");
  git("add", "-A");
  git("commit", "-qm", "first");
  write("docs/report.html", page("second"));
  write("docs/look.css", look(102));
  git("commit", "-qam", "second");
  write("docs/report.html", page("third"));
  write("docs/look.css", look(103));
  fs.unlinkSync(join(sb.cwd, "docs", "gone.html"));
  // The same video with an empty element at its end.
  write("media/clip.webm", Buffer.concat([TINY_WEBM, Buffer.from("ec8100", "hex")]));
  write("media/voice.wav", makeWav(2));
  write("media/fresh.wav", makeWav(3));
  write("media/broken.mp3", Buffer.alloc(3000));
  write("notes.md", "# two\n");
  write("plain.txt", "text\n");

  await sb.startAppDaemon();
  await sb.api("/api/sessions", {
    method: "POST",
    body: JSON.stringify({ agent_plugin_id: "shell", cwd: sb.cwd }),
  });
  const chrome = await sb.startChrome();
  const { S, evalJs, waitFor } = await chrome.openPage(`${sb.http}/`);
  const shoot = async (name) => {
    if (!process.env.ASM_TEST_SHOTS) return;
    const { data } = await S("Page.captureScreenshot");
    fs.writeFileSync(join(process.env.ASM_TEST_SHOTS, `${name}.png`), Buffer.from(data, "base64"));
  };

  // ── page helpers ───────────────────────────────────────────────────────────
  /** A real click: playing a sound takes one. False if `selector` finds nothing. */
  const click = async (selector, text = "") => {
    const at = JSON.parse(
      await evalJs(`(() => {
        const el = [...document.querySelectorAll(${JSON.stringify(selector)})].find((e) => e.textContent.includes(${JSON.stringify(text)}));
        if (!el) return "null";
        el.scrollIntoView({ block: "center" });
        const r = el.getBoundingClientRect();
        return JSON.stringify({ x: r.left + Math.min(r.width / 2, 60), y: r.top + r.height / 2 });
      })()`),
    );
    if (!at) return false;
    for (const type of ["mousePressed", "mouseReleased"]) {
      await S("Input.dispatchMouseEvent", { type, ...at, button: "left", clickCount: 1 });
    }
    return true;
  };
  const openChange = (name) => click(".changed-file", name);
  const close = async () => {
    await click(".diff-modal .btn", "close");
    return waitFor("!document.querySelector('.diff-modal')");
  };
  const tabs = () => evalJs("[...document.querySelectorAll('.diff-modal .mode-toggle .btn')].map((b) => b.textContent).join()");
  const captions = () => evalJs("[...document.querySelectorAll('.diff-modal figcaption')].map((c) => c.textContent).join()");
  const dialogSize = () => evalJs("(() => { const r = document.querySelector('.diff-modal').getBoundingClientRect(); return [r.left, r.top, r.width, r.height].join(); })()");
  /** Play each player from half a second before its end; returns their lengths. */
  const play = (tag, count) =>
    waitFor(`(() => { const all = [...document.querySelectorAll(".diff-modal ${tag}")]; return all.length === ${count} && all.every((m) => m.readyState >= 1); })()`).then((ready) =>
      ready ? evalJs(`Promise.all([...document.querySelectorAll(".diff-modal ${tag}")].map(async (m) => {
        const waited = m.paused;
        m.muted = true;
        m.currentTime = m.duration - 0.5;
        await new Promise((r) => m.addEventListener("seeked", r, { once: true }));
        const from = m.currentTime;
        const ended = new Promise((r) => m.addEventListener("ended", r, { once: true }));
        await m.play();
        await ended;
        return waited && Math.abs(m.duration - 0.5 - from) < 0.05 ? Math.round(m.duration) : "didn't seek";
      })).then((all) => all.join())`) : "not ready",
    );
  /** What the page in the preview reports, once it is `version`. */
  const framed = async (version) => {
    let seen = null;
    for (let i = 0; i < 40; i++) {
      const { targetInfos } = await chrome.send("Target.getTargets");
      for (const frame of targetInfos.filter((t) => t.type === "iframe" && t.url.includes("/api/preview/"))) {
        try {
          const { sessionId } = await chrome.send("Target.attachToTarget", { targetId: frame.targetId, flatten: true });
          const { result } = await chrome.send("Runtime.evaluate", { expression: "document.documentElement.dataset.result", returnByValue: true }, sessionId);
          await chrome.send("Target.detachFromTarget", { sessionId });
          if (result.value) seen = JSON.parse(result.value);
          if (seen?.text === version) return seen;
        } catch {
          /* the frame went away */
        }
      }
      await sleep(150);
    }
    return seen ?? {};
  };
  const isPage = (r, text, width) => r.text === text && r.width === `${width}px` && r.image === 1 && r.api === 403;

  await waitFor("!!document.querySelector('.session-row')");
  await evalJs("document.querySelector('.session-row').click()");
  check("the changes are listed", await waitFor("document.querySelectorAll('.changed-file').length === 9"));

  // ── videos and sounds ──────────────────────────────────────────────────────
  await openChange("clip.webm");
  check("video: both versions seek and play", (await play("video", 2)) === "2,2");
  check("video: they are named", (await captions()) === "Before,After", await captions());
  check("video: there is no text to switch to", (await tabs()) === "");
  await shoot("video");
  await close();

  await openChange("voice.wav");
  const lengths = await play("audio", 2);
  check("sound: the old version comes first, then the new", lengths === "1,2", lengths);
  await shoot("audio");
  await close();

  await openChange("fresh.wav");
  const fresh = await play("audio", 1);
  check("sound: a new file has one version, and no captions", fresh === "3" && (await captions()) === "", fresh);
  await close();

  await openChange("broken.mp3");
  check("sound: one that can't be played says so", await waitFor("/can't play this file\\.$/.test(document.querySelector('.diff-modal .diff-view')?.textContent)"));
  await close();

  // ── HTML pages ─────────────────────────────────────────────────────────────
  await openChange("report.html");
  check("page: it opens on its diff, with a Preview tab", (await tabs()) === "Diff,Whole file,Preview" && (await waitFor("!!document.querySelector('.diff-line.add')")), await tabs());
  const size = await dialogSize();
  await click(".mode-toggle .btn", "Preview");
  const now = await framed("third");
  check("page: Preview renders it, with the files around it and not the API", isPage(now, "third", 103), JSON.stringify(now));
  check("page: the dialog stays put when the tab changes", (await dialogSize()) === size, `${size} -> ${await dialogSize()}`);
  const fit = await evalJs("(() => { const f = document.querySelector('.page-frame').getBoundingClientRect(), d = document.querySelector('.diff-modal').getBoundingClientRect(); return f.width > d.width - 4 && f.height > d.height * 0.8 && f.bottom <= d.bottom; })()");
  check("page: it fills the dialog", fit);
  await shoot("page");
  await click(".mode-toggle .btn", "Whole file");
  check("page: Whole file still shows its source", await waitFor("document.querySelector('.file-lines')?.textContent.includes('<h1>third</h1>')"));
  await close();

  await openChange("gone.html");
  await click(".mode-toggle .btn", "Preview");
  const gone = await framed("gone");
  // Its neighbours are HEAD's, not the ones on disk.
  check("page: a deleted one renders as it was", isPage(gone, "gone", 102), JSON.stringify(gone));
  check("page: and says it was deleted", await evalJs("/was deleted/.test(document.querySelector('.diff-modal .file-note')?.textContent)"));
  await close();

  await click(".commit-row", "first");
  await waitFor("!!document.querySelector('.commit-file')");
  await click(".commit-file", "report.html");
  await waitFor("!!document.querySelector('.diff-modal')");
  await click(".mode-toggle .btn", "Preview");
  const first = await framed("first");
  check("page: from a commit, it and its files are that commit's", isPage(first, "first", 101), JSON.stringify(first));
  await close();
  await click(".commit-file", "voice.wav");
  const committed = await play("audio", 1);
  check("sound: a commit that adds one plays it", committed === "1", committed);
  await close();
  await click(".commit-modal .btn", "close");

  // ── what else opens there ──────────────────────────────────────────────────
  await openChange("notes.md");
  check("Markdown keeps its Preview tab", (await tabs()) === "Diff,Whole file,Preview", await tabs());
  // The dialog grows as the diff loads, and moves the tab from under a click.
  await waitFor("!!document.querySelector('.diff-line.add')");
  await click(".mode-toggle .btn", "Preview");
  check("Markdown still renders", await waitFor("document.querySelector('.markdown-preview h1')?.textContent === 'two'"));
  await close();
  await openChange("plain.txt");
  check("plain text has none", (await tabs()) === "Diff,Whole file", await tabs());
  const [, , width] = (await dialogSize()).split(",").map(Number);
  const flush = await evalJs("(() => { const v = document.querySelector('.diff-view').getBoundingClientRect(), d = document.querySelector('.diff-modal').getBoundingClientRect(); return v.width > d.width - 4 && d.bottom - v.bottom < 4; })()");
  check("a diff gets a wide dialog, and all of it", width === 900 && flush, `${width}px, ${flush ? "flush" : "padded"}`);
  await shoot("diff");
  await close();

  // ── on a phone ─────────────────────────────────────────────────────────────
  const phone = async (width, height) => {
    await S("Emulation.setDeviceMetricsOverride", { width, height, deviceScaleFactor: 1, mobile: true });
    await S("Emulation.setTouchEmulationEnabled", { enabled: true });
    if (!(await waitFor("!!document.querySelector('.details-sheet .changed-file')", 500))) {
      await waitFor("!!document.querySelector('.mobile-details-btn')");
      await evalJs("document.querySelector('.mobile-details-btn').click()");
      await waitFor("!!document.querySelector('.details-sheet .changed-file')");
    }
  };
  /** What is wrong with the sheet: off the screen, Close not at its right, or a
   *  version whose top no scrolling reaches. */
  const faults = () => evalJs(`(() => {
    const d = document.querySelector('.diff-modal').getBoundingClientRect(), out = [];
    if (d.left < 0 || d.right > innerWidth || d.bottom > innerHeight || d.top < 0) out.push('off the screen');
    const c = [...document.querySelectorAll('.diff-modal .btn')].find((b) => b.textContent === 'close').getBoundingClientRect();
    if (d.right - c.right > 20 || c.right > innerWidth) out.push('Close is at ' + Math.round(c.right) + ' of ' + d.right);
    const v = document.querySelector('.diff-view');
    for (const e of v.querySelectorAll('figcaption, video, img')) {
      if (e.getBoundingClientRect().top + v.scrollTop < v.getBoundingClientRect().top) out.push(e.tagName + ' cut off');
    }
    return out.join(', ');
  })()`);
  for (const [width, height] of [[320, 568], [844, 390]]) {
    await phone(width, height);
    for (const [name, ready] of [["plain.txt", ".diff-line"], ["clip.webm", ".video-diff video"], ["notes.md", ".diff-line"]]) {
      await openChange(name);
      await waitFor(`!!document.querySelector('.diff-modal ${ready}')`);
      await sleep(300); // a video takes its size when it loads
      const wrong = await faults();
      check(`${width}x${height}: ${name} fits the phone`, wrong === "", wrong);
      await shoot(`phone-${width}-${name}`);
      await close();
    }
  }
}

try {
  await main();
} catch (e) {
  check("no exception", false, e.stack);
}
sb.cleanup();
process.exit(report("changed videos, sounds and pages preview in the source control panel") ? 0 : 1);

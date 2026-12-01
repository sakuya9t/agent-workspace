// The session list's push channel (`GET /api/events`, docs/session-events.md),
// end to end against a sandboxed daemon:
//
//   1. The protocol, from a bare WebSocket: `hello` carries the attached set; a
//      terminal attach / detach elsewhere pushes the new set at once; creating
//      or stopping a session pushes a `sessions` hint.
//   2. The web client: with its events socket open the list poll drops to the
//      slow fallback, yet "in use" still appears and clears within a fraction of
//      a second of another client attaching / letting go, and a stopped session
//      leaves the live list just as fast. The fetch counter is what makes the
//      timing mean something: no poll ran in the window, so only a push can
//      have delivered the change.
//
//   cd client && npm run build             # once, to produce client/dist
//   node scripts/session-events-test.mjs   # sandboxed: daemon + chrome + sessions

import fs from "node:fs";
import { join } from "node:path";
import { createSandbox, checker, sleep } from "./lib/testenv.mjs";

const { check, report } = checker();
const sb = await createSandbox("asm-events");

// Fast enough that only a push explains it: the old poll alone was 1.5 s, and
// the fallback poll with the socket open is 10 s.
const PUSH_MS = 700;

/** An events socket that queues every frame it receives. */
function events() {
  const ws = new WebSocket(`ws://${sb.base}/api/events`);
  const st = { ws, frames: [], waiters: [] };
  ws.onmessage = (ev) => {
    const m = JSON.parse(String(ev.data));
    st.frames.push(m);
    st.waiters = st.waiters.filter((w) => !w(m));
  };
  /** Resolve with the next frame (queued or future) matching `pred`, or null. */
  st.next = (pred, ms = 3000) =>
    new Promise((resolve) => {
      const i = st.frames.findIndex(pred);
      if (i >= 0) return resolve(st.frames.splice(0, i + 1).pop());
      const t = setTimeout(() => resolve(null), ms);
      st.waiters.push((m) => {
        if (!pred(m)) return false;
        clearTimeout(t);
        st.frames.length = 0;
        resolve(m);
        return true;
      });
    });
  return st;
}

/** A terminal attach from "another client"; resolves once its snapshot arrives. */
function attach(id) {
  const ws = new WebSocket(`ws://${sb.base}/api/sessions/${id}/stream`);
  ws.binaryType = "arraybuffer";
  return new Promise((resolve, reject) => {
    ws.onmessage = () => resolve(ws);
    ws.onerror = reject;
  });
}

async function main() {
  await sb.startAppDaemon();
  const mk = async (name) => {
    const cwd = join(sb.cwd, name);
    fs.mkdirSync(cwd, { recursive: true });
    const { session } = await sb.api("/api/sessions", {
      method: "POST",
      body: JSON.stringify({ agent_plugin_id: "shell", cwd }),
    });
    return session;
  };

  // ============================================================ 1. protocol
  const alpha = await mk("alpha");
  const ev = events();
  const hello = await ev.next((m) => m.t === "hello");
  check("hello frame first, v1, nothing attached", hello?.v === 1 && hello.attached?.length === 0, JSON.stringify(hello));

  let t0 = Date.now();
  const term = await attach(alpha.id);
  const on = await ev.next((m) => m.t === "attached");
  check(
    "a terminal attach pushes the new attached set",
    on?.ids?.length === 1 && on.ids[0] === alpha.id,
    `${JSON.stringify(on)} after ${Date.now() - t0} ms`,
  );

  t0 = Date.now();
  term.close();
  const off = await ev.next((m) => m.t === "attached");
  check("its detach pushes the empty set", off?.ids?.length === 0, `${JSON.stringify(off)} after ${Date.now() - t0} ms`);

  await sleep(1100); // past the hint pacing window, so the next hint is immediate
  t0 = Date.now();
  const beta = await mk("beta");
  const hint = await ev.next((m) => m.t === "sessions");
  check("creating a session pushes a `sessions` hint", !!hint, `after ${Date.now() - t0} ms`);

  await sleep(1100);
  t0 = Date.now();
  await sb.api(`/api/sessions/${beta.id}/stop`, { method: "POST" });
  const hint2 = await ev.next((m) => m.t === "sessions");
  check("stopping one pushes another", !!hint2, `after ${Date.now() - t0} ms`);
  ev.ws.close();

  const gamma = await mk("gamma"); // a live one for the UI to stop

  // ============================================================== 2. client
  const chrome = await sb.startChrome();
  const page = await chrome.openPage("about:blank");
  const { S, evalJs, waitFor } = page;
  await S("Emulation.setDeviceMetricsOverride", { width: 1280, height: 800, deviceScaleFactor: 1, mobile: false });
  await S("Network.setCacheDisabled", { cacheDisabled: true });
  // Count list fetches, so a quick update can be told apart from a lucky poll.
  await S("Page.addScriptToEvaluateOnNewDocument", {
    source: `window.__lists = 0;
      const f = window.fetch;
      window.fetch = (u, ...a) => { if (String(u).endsWith("/api/sessions")) window.__lists++; return f(u, ...a); };`,
  });
  await S("Page.navigate", { url: `${sb.http}/` });
  check("session list renders", await waitFor("document.querySelectorAll('.session-row').length >= 2"));

  const row = (name) =>
    `[...document.querySelectorAll('.session-row')].find(r => r.querySelector('.session-title')?.textContent.trim() === '${name}')`;
  const inUse = (name) =>
    `!![...(${row(name)}?.querySelectorAll('.attn-badge') ?? [])].find(b => b.textContent.trim() === 'in use')`;
  /** ms until `expr` holds (polled tightly), or -1. */
  const until = async (expr, ms = 5000) => {
    const start = Date.now();
    while (Date.now() - start < ms) {
      if (await evalJs(expr)) return Date.now() - start;
      await sleep(20);
    }
    return -1;
  };

  // Let the socket's hello + catch-up fetch settle, then watch the poll.
  await sleep(2500);
  const before = await evalJs("window.__lists");
  await sleep(6000);
  const polled = (await evalJs("window.__lists")) - before;
  check("with the socket open the list is no longer polled every 1.5 s", polled <= 1, `${polled} fetches in 6 s`);

  // The badge is driven by the pushed set alone — not even a re-fetch — so no
  // list fetch may happen between the attach and the badge (bar the 10 s
  // fallback poll landing in that window by chance, hence three rounds).
  let fetchless = 0;
  for (let i = 1; i <= 3; i++) {
    let n0 = await evalJs("window.__lists");
    const other = await attach(alpha.id);
    const shown = await until(inUse("alpha"));
    if ((await evalJs("window.__lists")) === n0) fetchless++;
    check(`#${i} "in use" appears when another client attaches`, shown >= 0 && shown < PUSH_MS, `${shown} ms`);
    n0 = await evalJs("window.__lists");
    other.close();
    const cleared = await until(`!(${inUse("alpha")})`);
    if ((await evalJs("window.__lists")) === n0) fetchless++;
    check(`#${i} ...and clears when it lets go`, cleared >= 0 && cleared < PUSH_MS, `${cleared} ms`);
    await sleep(500);
  }
  check("the badge moved without a list fetch", fetchless >= 5, `${fetchless}/6 transitions fetch-free`);

  const dotTitle = `${row("gamma")}?.querySelector('.status-dot')?.title`;
  const liveTitle = await evalJs(dotTitle);
  await sleep(1100);
  await sb.api(`/api/sessions/${gamma.id}/stop`, { method: "POST" });
  const moved = await until(`(${dotTitle}) !== ${JSON.stringify(liveTitle)}`);
  // It leaves the live tree for history, so "changed" may well mean "gone".
  check(
    "a stopped session leaves the running state within a fraction of a second",
    liveTitle === "running" && moved >= 0 && moved < PUSH_MS + 300,
    `${moved} ms (${liveTitle} → ${(await evalJs(dotTitle)) ?? "moved to history"})`,
  );

  await chrome.send("Target.closeTarget", { targetId: page.targetId }).catch(() => {});
  chrome.ws.close();
  return report("session-list changes are pushed, not waited for");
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

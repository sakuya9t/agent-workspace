// Headless-Chrome verification of the mobile "jump to latest" pill (.term-jump),
// at a phone viewport with touch emulation on. The point of the feature is that
// ONE affordance has to serve two scroll models that share the terminal, so this
// drives a real shell session into each shape and asserts both:
//
//   A. TERMINAL-owned scrollback (codex, a shell, any ended-session replay).
//      The drag moves xterm's own viewport. The pill must appear only once the
//      view has left the tail, and scroll it back exactly.
//
//   B. APP-owned scroll (claude, or any TUI holding mouse reporting). The drag
//      never touches the viewport — it leaves as a mouse report and the app
//      redraws its window from its own transcript, so xterm's buffer does not
//      move a single line and cannot see that anything scrolled. The pill must
//      still appear, and tapping it must hand the app back exactly as many
//      wheel-DOWN reports as it was sent wheel-UPs.
//
//   C. The app keeps its scroll after the client that scrolled it is gone. A
//      session left scrolled back, here or on another device, used to open in
//      the middle of its history with no pill, and the pill then only went back
//      to where the view had opened. The daemon now counts the wheel reports
//      from every client and tells each attach. Opening the session must hand
//      back everything the app holds; a reconnect must keep the user's place
//      and leave the pill able to go all the way.
//
//   cd client && npm run build         # once, to produce client/dist
//   node scripts/term-jump-test.mjs    # sandboxed: daemon + chrome + sessions
//
// Same-origin loopback ⇒ no token. Node 18+ (global fetch/WS). See also
// docs/mobile-ui.md and docs/terminal-scrollback.md (where the two models are
// diagnosed), plus scripts/touch-select-test.mjs for the gesture layer itself.

import fs from "node:fs";
import { join } from "node:path";
import { createSandbox, checker, sleep } from "./lib/testenv.mjs";

const { check, report } = checker();
const sb = await createSandbox("asm-jump");

// Where session B's pty writes every byte we send it. A file, not the echoed
// screen: a mouse report is 13-ish glyphs and would wrap across terminal rows,
// so counting it out of the rendered text is a lie waiting to happen.
const REPORTS = "reports.txt";

async function main() {
  await sb.startAppDaemon();
  const mkSession = async () => {
    const { session } = await sb.api("/api/sessions", {
      method: "POST",
      body: JSON.stringify({ agent_plugin_id: "shell", cwd: sb.cwd }),
    });
    return session;
  };
  const a = await mkSession();
  const b = await mkSession();
  check("two shell sessions created", a.status === "running" && b.status === "running");

  const chrome = await sb.startChrome();
  const page = await chrome.openPage("about:blank");
  const { S, evalJs, waitFor } = page;

  // Phone: 390×844 matches PHONE_MQ's (max-width:599px) and touch emulation makes
  // (pointer: coarse) match — together they mount MobileShell, which owns the pill.
  await S("Emulation.setDeviceMetricsOverride", {
    width: 390,
    height: 844,
    deviceScaleFactor: 3,
    mobile: true,
  });
  await S("Emulation.setTouchEmulationEnabled", { enabled: true, maxTouchPoints: 5 });
  await S("Network.setCacheDisabled", { cacheDisabled: true }); // else a stale index.html runs the OLD bundle
  // Part C needs the page's stream sockets (to drop one, forcing a reconnect)
  // and the text frames they carried. A takeover confirm() would freeze every
  // evaluate in the renderer, so answer it up front.
  await S("Page.addScriptToEvaluateOnNewDocument", {
    source: `(() => {
      const W = window.WebSocket;
      window.__socks = [];
      window.__text = [];
      window.WebSocket = class extends W {
        constructor(...a) {
          super(...a);
          window.__socks.push(this);
          this.addEventListener("message", (e) => {
            if (typeof e.data === "string") window.__text.push(e.data);
          });
        }
      };
      window.confirm = () => true;
    })();`,
  });
  await S("Page.navigate", { url: `${sb.http}/` });
  check("mobile shell mounts at phone width", await waitFor("!!document.querySelector('.mobile-shell')"));

  // --- helpers -------------------------------------------------------------
  // The two rows are indistinguishable in the tree (same agent, same cwd), so
  // they are taken by position. Which is which never matters: each half of the
  // test is self-contained, and they share the one sandbox cwd.
  const openSession = async (i) => {
    await waitFor("document.querySelectorAll('.session-row').length >= 2");
    await evalJs(`document.querySelectorAll('.session-row')[${i}].click()`);
    await waitFor("!!document.querySelector('.mobile-term-header')");
    await waitFor(
      "!document.querySelector('.terminal-loading') && (document.querySelector('.terminal-mount .xterm-rows')?.innerText||'').trim().length > 0",
    );
  };
  const enter = async () => {
    await S("Input.dispatchKeyEvent", {
      type: "keyDown", key: "Enter", code: "Enter", windowsVirtualKeyCode: 13, text: "\r",
    });
    await S("Input.dispatchKeyEvent", { type: "keyUp", key: "Enter", code: "Enter", windowsVirtualKeyCode: 13 });
  };
  const run = async (cmd) => {
    await evalJs("document.querySelector('.xterm-helper-textarea').focus()");
    await S("Input.insertText", { text: cmd });
    await enter();
  };
  // Finger down ⇒ content moves down ⇒ the view travels toward OLDER output.
  // That is a wheel-UP, whichever model consumes it.
  const swipeBack = async (steps = 10) => {
    const x = 190;
    const y0 = 300;
    await S("Input.dispatchTouchEvent", { type: "touchStart", touchPoints: [{ x, y: y0 }] });
    for (let i = 1; i <= steps; i++) {
      await S("Input.dispatchTouchEvent", { type: "touchMove", touchPoints: [{ x, y: y0 + i * 18 }] });
      await sleep(16);
    }
    await S("Input.dispatchTouchEvent", { type: "touchEnd", touchPoints: [] });
    await sleep(200);
  };
  const pill = "document.querySelector('.term-jump')";
  const tapPill = async () => {
    await evalJs(`${pill}.click()`);
    await sleep(400);
  };
  const SCROLL_TOP = "Math.round(document.querySelector('.xterm-viewport').scrollTop)";
  const SCROLL_MAX =
    "Math.round(document.querySelector('.xterm-viewport').scrollHeight - document.querySelector('.xterm-viewport').clientHeight)";

  // ================================================================== A
  // Terminal-owned scrollback: xterm's viewport is the scroll.
  await openSession(0);
  await run("seq 1 300");
  await waitFor("/\\b300\\b/.test(document.querySelector('.terminal-host').innerText)", 8000);
  await sleep(300);

  check("A pill hidden while the view sits at the live tail", await evalJs(`!${pill}`));

  await swipeBack();
  const scrolled = await evalJs(SCROLL_TOP);
  const bottom = await evalJs(SCROLL_MAX);
  check("A a back-drag really scrolled the viewport", scrolled < bottom, `scrollTop=${scrolled} max=${bottom}`);
  check("A pill appears once the view leaves the tail", await waitFor(`!!${pill}`, 2000));

  await tapPill();
  const returned = await evalJs(SCROLL_TOP);
  check("A tapping it returns the viewport to the bottom", returned === bottom, `scrollTop=${returned} max=${bottom}`);
  check("A pill hides itself again at the tail", await waitFor(`!${pill}`, 2000));

  // ================================================================== B
  // App-owned scroll: the claude shape. `?1049h` = alternate screen, `?1000h` +
  // `?1006h` = mouse reporting, SGR-encoded — exactly what claude arms and
  // re-arms (docs/terminal-scrollback.md). `stty -icanon -echo` + `cat` makes the
  // pty write every byte it is sent straight to a file, unbuffered and unechoed:
  // the ground truth for what the "app" actually received.
  await evalJs("window.history.back()");
  await waitFor("!!document.querySelector('.mobile-home-header')");
  await openSession(1);
  await run(`printf '\\e[?1049h\\e[?1000h\\e[?1006h'; stty -icanon -echo; cat > ${REPORTS}`);
  // The alternate screen comes up blank, and with echo off nothing lands on it —
  // so an empty grid where the command line just was IS the buffer switch.
  check(
    "B terminal entered the alternate screen",
    await waitFor("document.querySelector('.terminal-host').innerText.trim().length === 0", 5000),
  );
  check(
    "B app took the mouse (xterm forwards the wheel to it)",
    await waitFor("document.querySelector('.xterm').classList.contains('enable-mouse-events')", 4000),
  );

  const reportsFile = join(sb.cwd, REPORTS);
  const countReports = () => {
    const raw = fs.existsSync(reportsFile) ? fs.readFileSync(reportsFile, "latin1") : "";
    return {
      up: (raw.match(/\x1b\[<64;/g) || []).length,
      down: (raw.match(/\x1b\[<65;/g) || []).length,
      // The distinct "col;row" cells the wheel reports were aimed at.
      cells: [...new Set([...raw.matchAll(/\x1b\[<6[45];(\d+);(\d+)M/g)].map((m) => `${m[1]};${m[2]}`))],
    };
  };

  check("B pill hidden before anything is scrolled", await evalJs(`!${pill}`));
  const topBefore = await evalJs(SCROLL_TOP);

  await swipeBack();
  await sleep(300);
  const sent = countReports();
  check("B the back-drag reached the app as wheel-UP reports", sent.up > 0, `${sent.up} × \\e[<64`);
  // A report names the cell under the wheel, and a TUI may scroll only the pane
  // there. The swipe used to report from (1,1) — a bare WheelEvent's (0,0) — and
  // codex 0.170+ drops a wheel over row 1 (its pinned copy of the latest prompt)
  // and over its composer rows, so on a phone it never scrolled. It must aim at
  // the middle of the grid, whatever row the finger started on.
  const gridRows = await evalJs("document.querySelectorAll('.terminal-mount .xterm-rows > div').length");
  const [col, rowAt] = (sent.cells[0] ?? "1;1").split(";").map(Number);
  check(
    "B the swipe's reports are aimed at the middle of the grid, not the (1,1) corner",
    sent.cells.length === 1 && col > 1 && Math.abs(rowAt - Math.ceil(gridRows / 2)) <= 1,
    `cells=${sent.cells.join(" ")} rows=${gridRows}`,
  );
  check(
    "B xterm's own viewport did NOT move (nothing for it to scroll)",
    (await evalJs(SCROLL_TOP)) === topBefore,
    `scrollTop=${topBefore}`,
  );
  check("B pill appears anyway — the app's scroll is tracked", await waitFor(`!!${pill}`, 2000));

  await tapPill();
  await sleep(400);
  const back = countReports();
  check(
    "B tapping it hands the app back exactly as many wheel-DOWNs",
    back.down === sent.up && back.up === sent.up,
    `up=${back.up} down=${back.down}`,
  );
  check(
    "B ...aimed at the same cell the swipe scrolled",
    back.cells.length === 1 && back.cells[0] === sent.cells[0],
    `cells=${back.cells.join(" ")}`,
  );
  check("B pill hides itself again", await waitFor(`!${pill}`, 2000));

  // A second drag re-arms it: the counter is state, not a one-shot.
  await swipeBack(4);
  check("B pill returns on the next back-drag", await waitFor(`!!${pill}`, 2000));

  // ================================================================== C
  // Its own session, in a directory of its own, so its row can be found by
  // title again after leaving it (the other two rows look identical).
  await evalJs("window.history.back()");
  await waitFor("!!document.querySelector('.mobile-home-header')");
  const cDir = join(sb.cwd, "jumpC");
  fs.mkdirSync(cDir);
  const c = (
    await sb.api("/api/sessions", {
      method: "POST",
      body: JSON.stringify({ agent_plugin_id: "shell", cwd: cDir }),
    })
  ).session;
  const cRow = `[...document.querySelectorAll('.session-row')].find((r) => r.querySelector('.session-title')?.textContent === 'jumpC')`;
  const openC = async () => {
    await waitFor(`!!${cRow}`);
    await evalJs(`${cRow}.click()`);
    await waitFor("!!document.querySelector('.mobile-term-header')");
    await waitFor(
      "!!document.querySelector('.terminal-mount .xterm') && !document.querySelector('.terminal-loading')",
    );
  };
  const goHome = async () => {
    await evalJs("window.history.back()");
    await waitFor("!!document.querySelector('.mobile-home-header')");
    await sleep(300);
  };
  const cFile = join(cDir, "c-reports.txt");
  const cCount = () => {
    const raw = fs.existsSync(cFile) ? fs.readFileSync(cFile, "latin1") : "";
    return {
      up: (raw.match(/\x1b\[<64;/g) || []).length,
      down: (raw.match(/\x1b\[<65;/g) || []).length,
    };
  };
  /** Wait for the app to have received `down` wheel-DOWNs in all, then give
   *  any extra ones time to arrive, so an overshoot is caught too. */
  const settleDowns = async (down) => {
    for (let i = 0; i < 40 && cCount().down < down; i++) await sleep(100);
    await sleep(600);
    return cCount();
  };
  const lastWheelFrame = () =>
    evalJs("JSON.parse(window.__text.filter((t) => t.startsWith('{\"t\":\"wheel\"')).at(-1) ?? 'null')");

  await openC();
  await waitFor("(document.querySelector('.terminal-mount .xterm-rows')?.innerText||'').trim().length > 0");
  await run(`printf '\\e[?1049h\\e[?1000h\\e[?1006h'; stty -icanon -echo; cat > c-reports.txt`);
  check(
    "C app on the alternate screen, holding the mouse",
    (await waitFor("document.querySelector('.terminal-host').innerText.trim().length === 0", 5000)) &&
      (await waitFor("document.querySelector('.xterm').classList.contains('enable-mouse-events')", 4000)),
  );

  // C1. Scrolled back, left, opened again: the reported bug.
  await swipeBack();
  await sleep(300);
  const c1 = cCount();
  check("C1 the back-drag reached the app", c1.up > 0 && c1.down === 0, `up=${c1.up} down=${c1.down}`);
  await goHome();
  await openC();
  const c1b = await settleDowns(c1.up);
  check(
    "C1 opening the session again hands back every wheel-UP the app was left holding",
    c1b.down === c1.up && c1b.up === c1.up,
    `up=${c1b.up} down=${c1b.down}`,
  );
  check("C1 ...because the daemon said how many", (await lastWheelFrame())?.up === c1.up);
  check("C1 no pill: the app is back at its tail", await evalJs(`!${pill}`));
  check(
    "C1 the wheel frame is not printed into the terminal",
    await evalJs("document.querySelector('.terminal-host').innerText.trim().length === 0"),
  );

  // C2. Scrolled back by ANOTHER client (a desktop's wheel, say), then opened here.
  await goHome();
  const other = new WebSocket(`ws://${sb.base}/api/sessions/${c.id}/stream`);
  await new Promise((res, rej) => {
    other.onopen = res;
    other.onerror = rej;
  });
  other.send(JSON.stringify({ t: "i", d: "\x1b[<64;20;10M".repeat(5) }));
  for (let i = 0; i < 30 && cCount().up < c1.up + 5; i++) await sleep(100);
  other.close();
  await sleep(300);
  const c2 = cCount();
  check("C2 the other client's 5 wheel-UPs reached the app", c2.up === c1.up + 5, `up=${c2.up}`);
  await openC();
  const c2b = await settleDowns(c2.down + 5);
  check(
    "C2 opening here hands back the other client's 5 as well",
    c2b.down === c2.down + 5 && c2b.up === c2.up,
    `up=${c2b.up} down=${c2b.down}`,
  );
  check("C2 no pill afterwards", await evalJs(`!${pill}`));

  // C3. A reconnect is not an opening: the user's place is kept, and the pill
  // still goes all the way back.
  await swipeBack(6);
  await sleep(300);
  const c3 = cCount();
  const held = c3.up - c2b.up;
  check("C3 scrolled back again, pill up", held > 0 && (await waitFor(`!!${pill}`, 2000)), `held=${held}`);
  const socksBefore = await evalJs("window.__socks.length");
  await evalJs("window.__socks.filter((s) => s.url.includes('/stream') && s.readyState === 1).forEach((s) => s.close())");
  check(
    "C3 the stream reconnected",
    await waitFor(
      `window.__socks.length > ${socksBefore} && window.__socks.at(-1).readyState === 1 && !document.querySelector('.terminal-reconnecting')`,
      8000,
    ),
  );
  await sleep(800);
  const c3b = cCount();
  check("C3 the reconnect sent the app nothing", c3b.down === c3.down && c3b.up === c3.up, `up=${c3b.up} down=${c3b.down}`);
  check("C3 the daemon's count came with it", (await lastWheelFrame())?.up === held);
  check("C3 pill still up after the reconnect", await evalJs(`!!${pill}`));
  await tapPill();
  const c3c = await settleDowns(c3.down + held);
  check(
    "C3 tapping it hands back everything held",
    c3c.down === c3.down + held && c3c.up === c3.up,
    `up=${c3c.up} down=${c3c.down} held=${held}`,
  );
  check("C3 pill hides itself again", await waitFor(`!${pill}`, 2000));

  await chrome.send("Target.closeTarget", { targetId: page.targetId }).catch(() => {});
  chrome.ws.close();
  return report("jump-to-latest works for both scroll models on a phone");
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

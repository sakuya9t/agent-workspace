// Headless-Chrome verification that text replaced in place (iOS dictation)
// reaches the pty once, as the final text, instead of once per guess.
//
//   cd client && npm run build             # once, to produce client/dist
//   node scripts/dictation-input-test.mjs  # sandboxed: daemon + chrome + session
//
// iOS dictation streams its running guess into xterm's hidden textarea. WebKit
// swaps each new guess in for the previous one by selecting the old text and
// inserting over it (WebPage::replaceDictatedText). The events are plain
// beforeinput/input `insertText` with no composition events. xterm forwards
// each event's `data` as if it were newly typed, so dictating "test test 123"
// reached the pty as "tetesttest testtest test 12test test 123test test 123".
//
// Chrome cannot dictate, but it does the same thing at the DOM level: select
// the previous guess with setSelectionRange, then Input.insertText the new one,
// and Chrome fires beforeinput/input `insertText` with the new guess as `data`
// and replaces the selection. That is the WebKit event sequence.
//
// Checked at two layers:
//   1. THE FRAMES the client sends (tap on WebSocket.prototype.send).
//   2. THE LINE the shell got: `echo` the dictated text and read the output,
//      so the DELs are proven to have edited the readline buffer correctly.
//
// Same-origin on loopback (baseUrl="" ⇒ loopback trust ⇒ no token). Node 18+.

import { createSandbox, checker, sleep } from "./lib/testenv.mjs";

const { check, report } = checker();
const sb = await createSandbox("asm-dictation");

const WS_TAP = `
  window.__sent = [];
  const nativeSend = WebSocket.prototype.send;
  WebSocket.prototype.send = function (data) {
    if (typeof data === "string") window.__sent.push(data);
    return nativeSend.call(this, data);
  };
`;

async function main() {
  await sb.startAppDaemon();
  const { session } = await sb.api("/api/sessions", {
    method: "POST",
    body: JSON.stringify({ agent_plugin_id: "shell", cwd: sb.cwd }),
  });
  check("session created for the UI", session.status === "running", session.id.slice(0, 8));

  const chrome = await sb.startChrome();
  const page = await chrome.openPage("about:blank");
  const { S, evalJs, waitFor } = page;
  await S("Page.addScriptToEvaluateOnNewDocument", { source: WS_TAP });
  // Phone-sized, touch: the shell the bug was reported from.
  await S("Emulation.setDeviceMetricsOverride", { width: 390, height: 844, deviceScaleFactor: 3, mobile: true });
  await S("Emulation.setTouchEmulationEnabled", { enabled: true, maxTouchPoints: 5 });
  await S("Page.navigate", { url: `${sb.http}/` });
  check("mobile shell mounts", await waitFor("!!document.querySelector('.mobile-shell')"));
  check("session row rendered", await waitFor("!!document.querySelector('.session-row')"));
  await evalJs("document.querySelector('.session-row').click()");
  check(
    "terminal live (shell prompt painted)",
    await waitFor(
      "!document.querySelector('.terminal-loading') && (document.querySelector('.terminal-mount .xterm-rows')?.innerText||'').trim().length > 0",
    ),
  );

  const focusTerm = () => evalJs("document.querySelector('.xterm-helper-textarea').focus()");
  const clearSent = () => evalJs("window.__sent.length = 0");
  /** The input the client put on the wire since the last clear, in order. */
  const typed = async () =>
    (await evalJs("window.__sent.slice()"))
      .map((f) => JSON.parse(f))
      .filter((f) => f.t === "i")
      .map((f) => f.d);
  const enter = async () => {
    const base = { key: "Enter", code: "Enter", windowsVirtualKeyCode: 13, nativeVirtualKeyCode: 13 };
    await S("Input.dispatchKeyEvent", { ...base, type: "keyDown", text: "\r" });
    await S("Input.dispatchKeyEvent", { ...base, type: "keyUp" });
  };
  /** Insert each guess over the one before it, as WebKit's dictation does. */
  const dictate = async (guesses) => {
    let prev = "";
    for (const g of guesses) {
      await evalJs(
        `(() => { const t = document.querySelector('.xterm-helper-textarea');
           t.setSelectionRange(t.value.length - ${prev.length}, t.value.length); })()`,
      );
      await S("Input.insertText", { text: g });
      prev = g;
      await sleep(60);
    }
  };
  /** The shell's output lines: the terminal text, joined across xterm's wraps. */
  const outputHasLine = (line) =>
    waitFor(
      `(document.querySelector('.terminal-host')?.innerText || '').split('\\n').some((l) => l.trim() === ${JSON.stringify(line)})`,
      6000,
    );

  // 1. The reported case: "test test 123", every guess extending the last,
  //    and the final guess repeating it.
  await focusTerm();
  await clearSent();
  await S("Input.insertText", { text: "echo " });
  await dictate(["te", "test", "test test", "test test 12", "test test 123", "test test 123"]);
  const wire1 = await typed();
  check(
    "a plain insertion still goes through xterm, once",
    wire1[0] === "echo ",
    JSON.stringify(wire1[0]),
  );
  check(
    "each guess sends only what it added",
    JSON.stringify(wire1.slice(1)) === JSON.stringify(["te", "st", " test", " 12", "3"]),
    JSON.stringify(wire1.slice(1)),
  );
  await enter();
  check("the shell got \"test test 123\" once", await outputHasLine("test test 123"));

  // 2. A guess that revises earlier text: DELs remove the changed tail first.
  //    "for" → "four" keeps "fo"; "four score" → "Four score" changes the
  //    first letter, so all ten characters go and come back.
  await focusTerm();
  await clearSent();
  await S("Input.insertText", { text: "echo " });
  await dictate(["for", "four", "four score", "Four score"]);
  const wire2 = await typed();
  check(
    "a revised guess sends DELs then the new tail",
    JSON.stringify(wire2.slice(1)) ===
      JSON.stringify(["for", "\x7fur", " score", "\x7f".repeat(10) + "Four score"]),
    JSON.stringify(wire2.slice(1)),
  );
  await enter();
  check("the shell got the revised text \"Four score\"", await outputHasLine("Four score"));

  return report("dictated text replaced in place reaches the pty once");
}

let ok = false;
try {
  ok = await main();
} catch (e) {
  console.error("ERROR", e);
} finally {
  sb.cleanup();
}
process.exit(ok ? 0 : 1);

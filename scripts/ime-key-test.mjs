// Headless-Chrome verification that what a Chinese phone keyboard types without
// a composition (punctuation, digits, spaces) reaches the pty, once.
//
//   cd client && npm run build       # once, to produce client/dist
//   node scripts/ime-key-test.mjs    # sandboxed: daemon + chrome + session
//
// Chrome has no such keyboard, so the event orders are played back. The first is
// a trace from a real iOS device (xtermjs/xterm.js#5835): keydown with keyCode 229,
// the text about 10 ms later, keyup. The rest are the orders other keyboards use,
// where a fix for the first can lose or double text (#6045, #6259).
//
// Checked at two layers: the frames the client sends, and the line the shell got.

import { createSandbox, checker, sleep } from "./lib/testenv.mjs";

const { check, report } = checker();
const sb = await createSandbox("asm-ime");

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
  await sb.api("/api/sessions", { method: "POST", body: JSON.stringify({ agent_plugin_id: "shell", cwd: sb.cwd }) });
  const chrome = await sb.startChrome();
  const { S, evalJs, waitFor } = await chrome.openPage("about:blank");
  await S("Page.addScriptToEvaluateOnNewDocument", { source: WS_TAP });
  await S("Emulation.setDeviceMetricsOverride", { width: 390, height: 844, deviceScaleFactor: 1, mobile: true });
  await S("Emulation.setTouchEmulationEnabled", { enabled: true });
  await S("Page.navigate", { url: `${sb.http}/` });
  await waitFor("!!document.querySelector('.session-row')");
  await evalJs("document.querySelector('.session-row').click()");
  check("terminal live", await waitFor("(document.querySelector('.terminal-mount .xterm-rows')?.innerText || '').trim().length > 0"));
  await evalJs("document.querySelector('.xterm-helper-textarea').focus()");

  const key = (type, code, k) =>
    S("Input.dispatchKeyEvent", { type, key: k, code: "", windowsVirtualKeyCode: code, nativeVirtualKeyCode: code });
  const text = (t) => S("Input.insertText", { text: t });
  /** A key as iOS plays it: the text comes well after the keydown. */
  const ios = async (ch, code = 229) => {
    await key("rawKeyDown", code, ch);
    await sleep(15);
    await text(ch);
    await key("keyUp", code === 229 ? 0 : code, ch);
  };
  const hardware = async (k, code) => {
    await S("Input.dispatchKeyEvent", { type: "keyDown", key: k === "\r" ? "Enter" : k, code: "", text: k, windowsVirtualKeyCode: code });
    await S("Input.dispatchKeyEvent", { type: "keyUp", key: k === "\r" ? "Enter" : k, code: "", windowsVirtualKeyCode: code });
  };
  /** Run `steps`; what reached the wire must be `want`, joined. */
  const expect = async (name, want, steps) => {
    await evalJs("window.__sent.length = 0");
    await steps();
    await sleep(120);
    const got = (await evalJs("window.__sent.slice()")).map((f) => JSON.parse(f)).filter((f) => f.t === "i").map((f) => f.d).join("");
    check(name, got === want, `${JSON.stringify(got)}, want ${JSON.stringify(want)}`);
  };
  /** Events in one task, as Android and desktop input methods send them. `{del}`
   *  and `{ins}` edit the textarea, without a beforeinput. */
  const oneTask = (steps) => evalJs(`(() => {
    const ta = document.querySelector('.xterm-helper-textarea');
    for (const s of ${JSON.stringify(steps)}) {
      if (s.ins) document.execCommand('insertText', false, s.ins);
      else if (s.del) document.execCommand('delete');
      else {
        const e = new KeyboardEvent(s.type, { key: s.key, bubbles: true, cancelable: true });
        Object.defineProperty(e, 'keyCode', { get: () => 229 });
        ta.dispatchEvent(e);
      }
    }
  })()`);

  // ── the reported case ──────────────────────────────────────────────────────
  await expect("the shell line starts with a hardware-typed word", "echo ", async () => {
    for (const [k, c] of [["e", 69], ["c", 67], ["h", 72], ["o", 79], [" ", 32]]) await hardware(k, c);
  });
  await expect("iOS: Chinese punctuation", "，。！？", async () => {
    for (const ch of "，。！？") await ios(ch);
  });
  await expect("iOS: digits", "1230", async () => {
    for (const ch of "1230") await ios(ch);
  });
  await expect("iOS: a space", " ", () => ios(" "));
  await expect("iOS: a second space turns the first into 。", "\x7f。", async () => {
    await key("rawKeyDown", 229, " ");
    await sleep(15);
    await evalJs("document.execCommand('delete')");
    await text("。");
    await key("keyUp", 32, " ");
  });
  await expect("a keyboard that reports no key code", "；", () => ios("；", 0));
  await expect("the candidate bar, which presses no key", "字", () => text("字"));
  await expect("Enter", "\r", () => hardware("\r", 13));
  check(
    "the shell got it all, once",
    await waitFor("(document.querySelector('.terminal-host')?.innerText || '').split('\\n').some((l) => l.trim() === '，。！？1230。；字')", 6000),
  );

  // ── with a composition ─────────────────────────────────────────────────────
  const compose = async (strokes, result) => {
    for (const s of strokes) {
      await key("rawKeyDown", 229, "Unidentified");
      await S("Input.imeSetComposition", { text: s, selectionStart: s.length, selectionEnd: s.length });
      await key("keyUp", 229, "Unidentified");
    }
    await text(result);
  };
  await expect("a composed character, once", "木", () => compose(["一", "一丨", "一丨丿"], "木"));
  await expect("composed, then punctuation and a digit", "木，1", async () => {
    await compose(["一", "一丨"], "木");
    await ios("，");
    await ios("1");
  });

  // ── the other orders ───────────────────────────────────────────────────────
  const down = (k) => ({ type: "keydown", key: k });
  const up = (k) => ({ type: "keyup", key: k });
  await expect("Android: the text in the keydown's task", "，2", () => oneTask([down("，"), { ins: "，" }, up("，"), down("2"), { ins: "2" }, up("2")]));
  await expect("Android: a backspace", "\x7f", () => oneTask([down("Unidentified"), { del: true }, up("Unidentified")]));
  await expect("macOS: the text before its keydown, keys overlapping", "jk", async () => {
    await text("j");
    await oneTask([down("j")]);
    await sleep(20);
    await text("k");
    await oneTask([down("k"), up("j"), up("k")]);
  });
  await expect("a hardware key, once", "a", () => hardware("a", 65));

  return report("what an input method types without composing reaches the pty once");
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

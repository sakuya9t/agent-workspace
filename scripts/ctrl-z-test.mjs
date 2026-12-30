// Regression: Ctrl-Z must not freeze an agent session. An agent TUI suspends on
// it and waits for a SIGCONT, but it is the pty's root process, so there is no
// shell to run `fg` in. The daemon keeps the key from agents; a shell session
// still gets it, for job control.
//
//   cargo build -p asm-daemon && (cd client && npm run build)
//   node scripts/ctrl-z-test.mjs        # sandboxed: daemon + chrome
//
// The agent is a stand-in: a script named `claude`, first on the daemon's PATH,
// that prints each byte it reads and suspends on Ctrl-Z the way Claude Code
// does. Every key is a real browser key press, on the desktop shell and through
// the phone key bar's Ctrl latch.

import fs from "node:fs";
import { join } from "node:path";
import { createSandbox, checker, sleep } from "./lib/testenv.mjs";

const { check, report } = checker();
const sb = await createSandbox("asm-ctrl-z");

const FAKE_AGENT = `#!/usr/bin/env node
const { stdin, stdout } = process;
stdin.setRawMode(true);
stdout.write("fake agent ready\\r\\n");
process.on("SIGCONT", () => { stdin.setRawMode(true); stdin.resume(); });
stdin.on("data", (d) => {
  for (const b of d) {
    stdout.write("<" + b.toString(16) + ">");
    if (b !== 0x1a) continue;
    stdout.write("SUSPENDED");
    stdin.setRawMode(false);
    stdin.pause();
    process.kill(0, "SIGTSTP"); // the kernel drops it: no shell above us
  }
});
setInterval(() => {}, 1000);
`;
const bin = join(sb.tmp, "bin");
fs.mkdirSync(bin, { recursive: true });
fs.writeFileSync(join(bin, "claude"), FAKE_AGENT, { mode: 0o755 });

async function main() {
  await sb.startAppDaemon("daemon", { PATH: `${bin}:${process.env.PATH}` });
  // A session is listed under the name of its folder.
  for (const agent_plugin_id of ["shell", "claude"]) {
    const cwd = join(sb.cwd, `the-${agent_plugin_id}`);
    fs.mkdirSync(cwd, { recursive: true });
    await sb.api("/api/sessions", {
      method: "POST",
      body: JSON.stringify({ agent_plugin_id, cwd }),
    });
  }
  const chrome = await sb.startChrome();
  const { S, evalJs, waitFor } = await chrome.openPage("about:blank");
  await S("Page.addScriptToEvaluateOnNewDocument", { source: `
    window.__sent = [];
    const send = WebSocket.prototype.send;
    WebSocket.prototype.send = function (data) {
      if (typeof data === "string") window.__sent.push(data);
      return send.call(this, data);
    };
  ` });
  const sentCtrlZ = () =>
    evalJs(`window.__sent.includes(${JSON.stringify(JSON.stringify({ t: "i", d: "\x1a" }))})`);
  const shows = (text) =>
    waitFor(`document.querySelector(".terminal-mount").innerText.includes(${JSON.stringify(text)})`);
  const screen = () => evalJs(`document.querySelector(".terminal-mount").innerText`);
  const focus = () => evalJs(`document.querySelector(".xterm-helper-textarea").focus()`);
  const type = async (text) => {
    await focus();
    await S("Input.insertText", { text });
    await sleep(200);
  };
  const key = async (name, code, modifiers = 0) => {
    await focus();
    const args = { key: name, windowsVirtualKeyCode: code, nativeVirtualKeyCode: code, modifiers };
    await S("Input.dispatchKeyEvent", { ...args, type: "keyDown" });
    await S("Input.dispatchKeyEvent", { ...args, type: "keyUp" });
    await sleep(200);
  };
  const ctrlZ = () => key("z", 90, 2);
  async function open(name) {
    const row = `[...document.querySelectorAll(".session-row")].find((r) => r.querySelector(".session-title")?.textContent === "the-${name}")`;
    await S("Page.navigate", { url: `${sb.http}/` });
    check(`${name}: listed`, await waitFor(`!!${row}`));
    await evalJs(`${row}.click()`);
    check(
      `${name}: terminal ready`,
      await waitFor(
        `!!document.querySelector(".xterm-helper-textarea") && !document.querySelector(".terminal-loading")`,
      ),
    );
  }

  // --- shell: job control keeps working ---
  await open("shell");
  await type("sleep 300");
  await key("Enter", 13);
  await sleep(500);
  await ctrlZ();
  check("shell: Ctrl-Z stops the foreground job", await shows("Stopped"));

  // --- agent, desktop ---
  await open("claude");
  check("agent: ready", await shows("fake agent ready"));
  await ctrlZ();
  check("agent: the browser did send Ctrl-Z", await sentCtrlZ());
  await type("q");
  check("agent: still reads the terminal after Ctrl-Z", await shows("<71>"));
  check("agent: never saw Ctrl-Z", !(await screen()).includes("<1a>"));
  await key("c", 67, 2);
  check("agent: other control keys still arrive", await shows("<3>"));

  // --- agent, phone: the key bar's Ctrl latch, then z ---
  await S("Emulation.setDeviceMetricsOverride", {
    width: 390, height: 844, deviceScaleFactor: 2, mobile: true,
  });
  await S("Emulation.setTouchEmulationEnabled", { enabled: true });
  await open("claude");
  check("phone: key bar shown", await waitFor(`!!document.querySelector(".term-keybar")`));
  check("phone: Ctrl latch pressed", await evalJs(`(() => {
    const b = [...document.querySelectorAll(".term-keybar button")].find((b) => b.textContent.trim() === "Ctrl");
    b?.click();
    return !!b;
  })()`));
  await type("z");
  check("phone: the latch did send Ctrl-Z", await sentCtrlZ());
  await type("w");
  check("phone: agent still reads the terminal", await shows("<77>"));
  check("phone: agent never saw Ctrl-Z", !(await screen()).includes("<1a>"));

  return report("Ctrl-Z suspends a shell's job and leaves agents running");
}

let ok = false;
try { ok = await main(); }
catch (e) { console.error(e); }
finally { sb.cleanup(); }
process.exit(ok ? 0 : 1);

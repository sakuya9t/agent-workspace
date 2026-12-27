// Headless-Chrome proof that a page opened from another machine asks for the
// enrollment token by itself, under "This machine", and keeps what it gets.
//
//   cargo build && (cd client && npm run build)
//   node scripts/host-sign-in-test.mjs
//
// The page is opened at this host's LAN address, so the daemon sees a remote
// device: loopback trust doesn't apply. Skips on a host without one.

import { execFileSync } from "node:child_process";
import { networkInterfaces } from "node:os";
import { join } from "node:path";
import fs from "node:fs";
import { createSandbox, checker, sleep, DAEMON_BIN } from "./lib/testenv.mjs";

const lan = Object.values(networkInterfaces())
  .flat()
  .find((a) => a.family === "IPv4" && !a.internal)?.address;
if (!lan) {
  console.log("SKIP — this host has no LAN address");
  process.exit(0);
}

const { check, report } = checker();
const sb = await createSandbox("asm-sign-in");
const page1 = `http://${lan}:${sb.port}/`;
const FIELD = "document.querySelector('.host-sign-in input')";
const SIGNED_IN = "!!document.querySelector('.session-row')";

async function main() {
  await sb.startAppDaemon("daemon", { ASM_BIND: `0.0.0.0:${sb.port}` });
  const token = execFileSync(DAEMON_BIN, ["token"], { env: sb.env(), encoding: "utf8" }).trim();
  await sb.api("/api/sessions", {
    method: "POST",
    body: JSON.stringify({ agent_plugin_id: "shell", cwd: sb.cwd }),
  });
  const refused = await fetch(`${page1}api/sessions`);
  check("the daemon refuses an unknown device", refused.status === 401, String(refused.status));

  const chrome = await sb.startChrome();

  // On the host itself nothing is asked.
  const local = await chrome.openPage(`${sb.http}/`);
  check("a page on the host is signed in", await local.waitFor(SIGNED_IN));
  check("…and shows no token field", !(await local.evalJs(`!!${FIELD}`)));

  // Another origin, so another localStorage: a new device.
  const { S, evalJs, waitFor } = await chrome.openPage(page1);
  const enter = async (text) => {
    await evalJs(`${FIELD}.focus(), ${FIELD}.select()`);
    await S("Input.insertText", { text });
    await S("Input.dispatchKeyEvent", { type: "keyDown", key: "Enter", code: "Enter", windowsVirtualKeyCode: 13, text: "\r" });
    await S("Input.dispatchKeyEvent", { type: "keyUp", key: "Enter", code: "Enter", windowsVirtualKeyCode: 13 });
  };
  check("a page from the LAN asks for the token", await waitFor(`!!${FIELD}`));
  check("…instead of an error", !(await evalJs("document.body.innerText.includes('unauthorized')")));

  await S("Emulation.setDeviceMetricsOverride", { width: 390, height: 844, deviceScaleFactor: 1, mobile: true });
  check(
    "the field and its button fit a phone",
    await waitFor(`(() => { const b = [${FIELD}, document.querySelector('.host-sign-in button')].map((e) => e?.getBoundingClientRect());
      return b.every((r) => r && r.width > 40 && r.left >= 0 && r.right <= innerWidth); })()`),
  );
  await S("Emulation.clearDeviceMetricsOverride");
  // The desktop layout has a field of its own: type only once it is the one.
  await waitFor(`innerWidth > 1000 && !document.querySelector('.mobile-shell') && !!${FIELD}`);
  await sleep(500);

  // The page polls every 1.5 s, and is refused each time.
  await evalJs(`${FIELD}.focus()`);
  await S("Input.insertText", { text: "half-typed" });
  await evalJs(`window.__field = ${FIELD}, 1`);
  await sleep(4000);
  check(
    "what is being typed survives the polls",
    await evalJs(`${FIELD} === window.__field && ${FIELD}.value === "half-typed" && document.activeElement === ${FIELD}`),
  );

  await enter("not-the-token");
  check(
    "a wrong token says so, and can be corrected",
    await waitFor("!!document.querySelector('.host-sign-in .error-line') && !document.querySelector('.host-sign-in button').disabled"),
    await evalJs("document.querySelector('.host-sign-in .error-line')?.innerText"),
  );
  await enter(token);
  check("the right one signs in", await waitFor(SIGNED_IN));

  await S("Page.reload");
  await sleep(500);
  check("a reload keeps it", await waitFor(SIGNED_IN));

  // The terminal's WebSocket takes the same token.
  await evalJs("document.querySelector('.session-row').click()");
  await waitFor("!!document.querySelector('.xterm-helper-textarea')");
  await sleep(1000);
  await evalJs("document.querySelector('.xterm-helper-textarea').focus()");
  await S("Input.insertText", { text: "echo works-$((40+2)) | tee out\n" });
  await S("Input.dispatchKeyEvent", { type: "keyDown", key: "Enter", code: "Enter", windowsVirtualKeyCode: 13, text: "\r" });
  check("a terminal opens and takes input", await waitFor("/works-42/.test(document.querySelector('.terminal-host').innerText)"));
  check("…in the session on the host", fs.existsSync(join(sb.cwd, "out")));

  const { devices } = await sb.api("/api/auth/devices");
  for (const d of devices) await sb.api(`/api/auth/devices/${d.id}/revoke`, { method: "POST" });
  await S("Page.reload");
  await sleep(500);
  check("a revoked device is asked again", await waitFor(`!!${FIELD}`), `${devices.length} device(s)`);

  chrome.ws.close();
  return report("a page from another machine signs in where it is refused");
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

// Reordering the sessions of a workspace by dragging them (ReorderList,
// `POST /api/sessions/:id/move`), with real mouse and touch input:
//
//   - a dragged session lands where the line shows, on every client, and stays
//     there; it is never opened by it
//   - Escape puts it back, and it can't leave its workspace
//   - a copilot moves with the session it reviews, a new session comes on top
//   - a finger scrolls the list, and picks a session up by resting on it; at the
//     edge of the view the list scrolls along
//
//   cargo build -p asm-daemon && (cd client && npm run build)
//   node scripts/session-order-test.mjs             # sandboxed: daemon + chrome
//   SHOTS=/some/dir node scripts/session-order-test.mjs   # also keep screenshots

import fs from "node:fs";
import { join } from "node:path";
import { execFileSync } from "node:child_process";
import { createSandbox, checker, sleep } from "./lib/testenv.mjs";

const { check, report } = checker();
const sb = await createSandbox("asm-order");

// Stand-ins for the agents: a copilot needs a coding agent on both sides.
const fakeBin = join(sb.tmp, "bin");
fs.mkdirSync(fakeBin);
for (const name of ["claude", "codex"])
  fs.writeFileSync(join(fakeBin, name), "#!/bin/sh\necho ready\nexec cat\n", { mode: 0o755 });
const startDaemon = () => sb.startAppDaemon("daemon", { PATH: `${fakeBin}:${process.env.PATH}` });

const post = (path, body) => sb.api(path, { method: "POST", body: JSON.stringify(body) });

/** Session names by id; the rows themselves all carry the workspace's name. */
const names = {};
async function workspace(name) {
  const root = join(sb.cwd, name);
  fs.mkdirSync(root);
  const git = (...args) => execFileSync("git", ["-C", root, ...args], { stdio: "ignore" });
  git("init", "-b", "main");
  git("-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "--allow-empty", "-m", "x");
  return (await post("/api/workspaces", { name, root_path: root })).workspace.id;
}
async function session(name, workspace_id, agent = "shell") {
  const { session: s } = await post("/api/sessions", {
    agent_plugin_id: agent,
    workspace_id,
    direct_checkout: true,
  });
  names[s.id] = name;
  return s.id;
}
/** The daemon's order of a workspace's sessions, by name. */
const kept = async (ws) =>
  (await sb.api("/api/sessions")).sessions
    .filter((s) => s.workspace_id === ws)
    .map((s) => names[s.id])
    .join(" ");

async function client(chrome, metrics, touch = false) {
  const page = await chrome.openPage("about:blank");
  const { S, evalJs } = page;
  await S("Emulation.setDeviceMetricsOverride", { deviceScaleFactor: 1, mobile: touch, ...metrics });
  if (touch) await S("Emulation.setTouchEmulationEnabled", { enabled: true, maxTouchPoints: 5 });
  await S("Network.setCacheDisabled", { cacheDisabled: true });
  await S("Page.navigate", { url: `${sb.http}/` });
  await page.waitFor("document.querySelectorAll('.reorder-list > div').length > 3");
  page.front = () => S("Page.bringToFront"); // a tab behind another one draws no frames

  /** Each workspace's rows as shown; a copilot's follows its session's with a +. */
  page.shown = async () => {
    const lists = await evalJs(`[...document.querySelectorAll('.reorder-list')].map((l) =>
      [...l.children].map((c) => [c.dataset.id, c.querySelectorAll('.copilot-row').length]))`);
    return lists.map((l) => l.map(([id, copilots]) => names[id] + "+".repeat(copilots)).join(" "));
  };
  page.shows = async (want, ms = 3000) => {
    for (const end = Date.now() + ms; Date.now() < end; await sleep(30))
      if ((await page.shown()).includes(want)) return true;
    return false;
  };
  const item = (name) =>
    `document.querySelector('.reorder-list > [data-id="${Object.keys(names).find((id) => names[id] === name)}"]')`;
  /** Where to take hold of a session: the title of its last row, its copilot's if it has one. */
  page.grab = (name) =>
    evalJs(`(() => { const r = [...${item(name)}.querySelectorAll('.session-title')].pop().getBoundingClientRect();
      return { x: Math.round(r.left + 8), y: Math.round(r.top + r.height / 2) }; })()`);
  /** A point on a session's rows, `part` of the way down. */
  page.at = (name, part = 0.5) =>
    evalJs(`(() => { const r = ${item(name)}.getBoundingClientRect();
      return { x: Math.round(r.left + 60), y: Math.round(r.top + r.height * ${part}) }; })()`);
  /** Where the line shows the held session would go. */
  page.line = () =>
    evalJs(`(() => { const e = document.querySelector('[data-drop]'); return e && [e.dataset.drop, e.dataset.id]; })()`).then(
      (l) => l && `${l[0]} ${names[l[1]]}`,
    );
  page.held = () => evalJs("!!document.querySelector('.reorder-list > .held')");
  page.opened = () => evalJs("!!document.querySelector('.session-row.active, .terminal-host')");
  page.scrolled = () => evalJs("document.querySelector('.panel.sessions .panel-body').scrollTop");
  page.shot = async (name) => {
    if (!process.env.SHOTS) return;
    const { data } = await S("Page.captureScreenshot", { format: "png" });
    fs.writeFileSync(join(process.env.SHOTS, `${name}.png`), Buffer.from(data, "base64"));
  };

  const mouse = (type, { x, y }) =>
    S("Input.dispatchMouseEvent", { type, x, y, button: "left", buttons: type === "mouseReleased" ? 0 : 1, clickCount: 1 });
  const finger = (type, at) =>
    S("Input.dispatchTouchEvent", { type, touchPoints: at ? [{ x: at.x, y: at.y }] : [] });
  page.down = (at) => (touch ? finger("touchStart", at) : mouse("mousePressed", at));
  page.up = (at) => (touch ? finger("touchEnd") : mouse("mouseReleased", at));
  page.go = async (from, to, steps = 8) => {
    for (let i = 1; i <= steps; i++) {
      const at = { x: from.x + ((to.x - from.x) * i) / steps, y: from.y + ((to.y - from.y) * i) / steps };
      await (touch ? finger("touchMove", at) : mouse("mouseMoved", at));
      await sleep(16);
    }
    await sleep(60); // the list follows frame by frame
  };
  page.drag = async (from, to) => {
    await page.down(from);
    await page.go(from, to);
    const line = await page.line();
    await page.up(to);
    return line;
  };
  return page;
}

async function main() {
  await startDaemon();
  const ws = await workspace("repo");
  const other = await workspace("other");
  for (const n of ["a", "b", "c", "d"]) await session(n, ws);
  for (const n of ["x", "y"]) await session(n, other);

  // ================================================================== mouse
  const chrome = await sb.startChrome();
  const desk = await client(chrome, { width: 1280, height: 900 });
  const second = await client(chrome, { width: 1280, height: 900 });
  await desk.front();
  check("the newest session is on top at first", await desk.shows("d c b a"), (await desk.shown()).join(" | "));

  let from = await desk.grab("a");
  let to = await desk.at("d", 0.2);
  await desk.down(from);
  await desk.go(from, to);
  check("a line shows where the dragged session would go", (await desk.line()) === "before d" && (await desk.held()));
  await desk.shot("1-mouse");
  await desk.up(to);
  check("it goes there", await desk.shows("a d c b"), (await desk.shown()).join(" | "));
  check("…without being opened", !(await desk.opened()));
  check("…on another client too", await second.shows("a d c b", 1500));
  check("…and the daemon keeps it", (await kept(ws)) === "a d c b", await kept(ws));

  check("the lower half of the last one is the end", (await desk.drag(await desk.grab("d"), await desk.at("b", 0.8))) === "after b");
  check("…and that is where it goes", await desk.shows("a c b d"));
  from = await desk.grab("a");
  to = await desk.at("b", 0.3);
  await desk.down(from);
  await desk.go(from, { x: from.x, y: from.y + 10 }, 2);
  await desk.up(to);
  check("a flick counts where it is let go", await desk.shows("c a b d"), (await desk.shown()).join(" | "));
  await desk.drag(await desk.grab("a"), await desk.at("c", 0.2));
  await desk.shows("a c b d");
  check("a drop next to itself changes nothing", (await desk.drag(await desk.grab("c"), await desk.at("b", 0.3))) === null);

  from = await desk.grab("d");
  to = await desk.at("a", 0.2);
  await desk.down(from);
  await desk.go(from, to);
  await desk.S("Input.dispatchKeyEvent", { type: "keyDown", key: "Escape", code: "Escape", windowsVirtualKeyCode: 27 });
  check("Escape puts it back", !(await desk.held()) && (await desk.line()) === null);
  await desk.up(to);
  await sleep(300);
  check("…and letting go then opens nothing", !(await desk.opened()) && (await kept(ws)) === "a c b d");

  // The other workspace is above or below, whichever way they are listed.
  const [above] = await desk.shown();
  const upwards = above === "y x";
  await desk.drag(await desk.grab("c"), await desk.at(upwards ? "y" : "x"));
  const want = upwards ? "c a b d" : "a b d c";
  check("it stays in its workspace", (await desk.shows(want)) && (await kept(other)) === "y x", (await desk.shown()).join(" | "));

  from = await desk.evalJs(`(() => { const r = document.querySelector('.reorder-list .action-icon-stop').getBoundingClientRect();
    return { x: r.left + 4, y: r.top + 4 }; })()`);
  await desk.down(from);
  await desk.go(from, { x: from.x, y: from.y + 80 });
  check("a press on a button drags nothing", !(await desk.held()));
  await desk.up({ x: from.x, y: from.y + 80 });

  await session("e", ws);
  check("a new session comes on top", await desk.shows(`e ${want}`), (await desk.shown()).join(" | "));

  const main = await session("main", ws, "claude");
  const pair = await post(`/api/sessions/${main}/copilot`, { agent_plugin_id: "codex" });
  names[(pair.session ?? pair.copilot ?? pair).id] = "copilot";
  check("a copilot is under its session", await desk.shows(`main+ e ${want}`), (await desk.shown()).join(" | "));
  const last = want.split(" ").pop();
  await desk.drag(await desk.grab("main"), await desk.at(last, 0.8));
  check("dragging the copilot moves both", await desk.shows(`e ${want} main+`), (await desk.shown()).join(" | "));

  await desk.down(await desk.grab("e"));
  await desk.up(await desk.grab("e"));
  check("a click still opens a session", await desk.waitFor("!!document.querySelector('.session-row.active')"));

  // ================================================================== touch
  // Short enough that the list has to scroll.
  const phone = await client(chrome, { width: 390, height: 480 }, true);
  check("the phone shows the same order", await phone.shows(`e ${want} main+`), (await phone.shown()).join(" | "));
  await phone.evalJs(`document.querySelector('.reorder-list > [data-id="${Object.keys(names).find((id) => names[id] === "e")}"]').scrollIntoView({ block: "start" })`);
  await phone.evalJs("document.querySelector('.panel.sessions .panel-body').scrollTop -= 40");
  await sleep(200);

  const before = await kept(ws);
  let y0 = await phone.scrolled();
  from = await phone.grab(want.split(" ")[1]);
  await phone.drag(from, { x: from.x, y: from.y - 120 });
  await sleep(400);
  check("a swipe scrolls", (await phone.scrolled()) > y0 && (await kept(ws)) === before, `${y0} -> ${await phone.scrolled()}`);

  await phone.evalJs(`document.querySelector('.panel.sessions .panel-body').scrollTop = ${y0}`);
  await sleep(300);
  const [first, next] = want.split(" ");
  from = await phone.grab("e");
  await phone.down(from);
  await sleep(600);
  check("resting on a session picks it up", await phone.held());
  to = await phone.at(first, 0.8);
  await phone.go(from, to);
  check("…and the list stays put under it", (await phone.scrolled()) === y0 && (await phone.line()) === `before ${next}`, `${await phone.line()} ${await phone.scrolled()}`);
  await phone.shot("2-touch");
  await phone.up();
  const moved = [first, "e", ...want.split(" ").slice(1)].join(" ");
  check("…and it goes where it is let go", await phone.shows(`${moved} main+`), (await phone.shown()).join(" | "));
  check("…without being opened", !(await phone.opened()));

  from = await phone.grab(first);
  y0 = await phone.scrolled();
  await phone.down(from);
  await sleep(600);
  await phone.go(from, { x: from.x, y: 470 });
  await sleep(1500);
  check("at the edge of the view the list scrolls along", (await phone.scrolled()) > y0 && (await phone.line()) === "after main", `${y0} -> ${await phone.scrolled()}, ${await phone.line()}`);
  await phone.shot("3-touch-edge");
  await phone.up();
  const final = moved.split(" ").slice(1).concat("main+", first).join(" ");
  check("…so it can go to the end", await phone.shows(final), (await phone.shown()).join(" | "));

  // ================================================================ restart
  const order = await kept(ws);
  sb.stop("daemon");
  await sb.waitExit("daemon");
  await startDaemon();
  check("the order survives a restart of the daemon", (await kept(ws)) === order, `${order} -> ${await kept(ws)}`);
}

let pass = false;
try {
  await main();
  pass = report("sessions are reordered by dragging, on every client");
} catch (e) {
  console.error(e);
} finally {
  sb.cleanup();
}
process.exit(pass ? 0 : 1);
